//! I-NG9: what one request brings is bounded, and an object that is larger comes in
//! parts. Without this a client that never ends its stream fills the server's memory.

use kiseki_audit::operations::Operation;
use kiseki_proto::native_contract::RequestPrincipal;
use kiseki_proto::native_gateway_kernel::{
    classify_write_rpc_mode, stream_frame_transition, MAX_SINGLE_STREAM_BYTES,
};
use kiseki_proto::v1::native as np;
use tonic::{Code, Status, Streaming};

use super::server::{require_control, ServerImpl};

/// Up to here a client sends one message (ADR-042 §7.2). The server does not insist.
const INLINE_THRESHOLD: u64 = 8 << 10;

/// ADR-042 §7.2.
#[allow(clippy::result_large_err)] // As every answer here.
pub(super) fn fits_one_stream(bytes: usize) -> Result<(), Status> {
    if classify_write_rpc_mode(bytes as u64, INLINE_THRESHOLD) == 2 {
        return Err(Status::out_of_range(format!(
            "stream_cap_exceeded: one request brings {MAX_SINGLE_STREAM_BYTES} bytes at most, \
             send the object as a multipart upload"
        )));
    }
    Ok(())
}

/// What a stream brought, and why no more of it was read if it was refused. The first
/// part says who asks, so it is there for the record also then.
type Brought<H> = (Option<H>, Result<Vec<u8>, Status>);

/// Adds what a frame brought to `data`, or nothing if that is more than one stream may
/// bring.
#[allow(clippy::result_large_err)]
fn stage(data: &mut Vec<u8>, frame: &[u8]) -> Result<(), Status> {
    fits_one_stream(data.len().saturating_add(frame.len()))?;
    data.extend_from_slice(frame);
    Ok(())
}

/// The next frame. One that alone is larger than the cap is refused by the decoder.
async fn next<T>(stream: &mut Streaming<T>) -> Result<Option<T>, Status> {
    let frame = stream.message().await;
    frame.map_err(|why| match why.code() {
        Code::OutOfRange => fits_one_stream(usize::MAX).err().unwrap_or(why),
        _ => why,
    })
}

/// What the frames of `PutObjectStream` bring, up to its `Commit`.
pub(super) async fn object_of(
    mut stream: Streaming<np::PutObjectChunk>,
) -> Brought<np::PutObjectRequest> {
    use np::put_object_chunk::Kind;
    let mut header: Option<np::PutObjectRequest> = None;
    let read = async {
        let mut data = Vec::new();
        let mut state: u8 = 0; // 0 = Uninit, 1 = Active, 2 = Committed, 3 = AbortedError
        let mut turn = |frame, why| {
            state = stream_frame_transition(state, frame);
            (state != 3)
                .then_some(())
                .ok_or_else(|| Status::invalid_argument(why))
        };
        while let Some(chunk) = next(&mut stream).await? {
            match chunk.kind {
                None => return Err(Status::invalid_argument("PutObjectChunk.kind required")),
                Some(Kind::First(mut first)) => {
                    turn(0, "First sent more than once on PutObjectStream")?;
                    // It would be held beside what is counted.
                    let nothing = std::mem::take(&mut first.data).is_empty();
                    header = Some(first);
                    if !nothing {
                        return Err(Status::invalid_argument(
                            "First of PutObjectStream brings no data: that comes in Data",
                        ));
                    }
                }
                Some(Kind::Data(frame)) => {
                    turn(1, "Data before First on PutObjectStream")?;
                    stage(&mut data, &frame)?;
                }
                Some(Kind::Commit(_)) => {
                    turn(2, "Commit before First on PutObjectStream")?;
                    return Ok(data);
                }
            }
        }
        Err(Status::aborted(
            "PutObjectStream ended without explicit Commit",
        ))
    };
    let read = read.await;
    (header, read)
}

/// What the frames of `PutPart` bring, up to the end of the stream.
pub(super) async fn part_of(mut stream: Streaming<np::PutPartChunk>) -> Brought<np::PutPartHeader> {
    use np::put_part_chunk::Kind;
    let mut header = None;
    let read = async {
        let mut data = Vec::new();
        while let Some(chunk) = next(&mut stream).await? {
            match chunk.kind {
                None => return Err(Status::invalid_argument("PutPartChunk.kind required")),
                Some(Kind::Header(_)) if header.is_some() => {
                    return Err(Status::invalid_argument(
                        "Header sent more than once on PutPart",
                    ));
                }
                Some(Kind::Header(first)) => header = Some(first),
                Some(Kind::Data(_)) if header.is_none() => {
                    return Err(Status::invalid_argument("Data before Header"));
                }
                Some(Kind::Data(frame)) => stage(&mut data, &frame)?,
            }
        }
        Ok(data)
    };
    let read = read.await;
    (header, read)
}

impl ServerImpl {
    /// The answer to a client whose stream was refused before its end. It is a request like
    /// the others: of somebody, and on record (I-NG7). Without a first part nobody can tell
    /// whose it is.
    pub async fn stream_refused(
        &self,
        principal: &dyn RequestPrincipal,
        control: &Option<np::ControlFields>,
        operation: Operation,
        why: Status,
    ) -> Status {
        let Ok(control) = require_control(control) else {
            return why;
        };
        let act = async {
            let by = self.asks(principal, control, operation).await?;
            self.recorded(&by, async { Err(why) }).await
        };
        let answer: Result<(), Status> = act.await;
        answer
            .err()
            .unwrap_or_else(|| Status::internal("no answer"))
    }
}
