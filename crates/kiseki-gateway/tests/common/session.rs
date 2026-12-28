//! An `NFSv4.1` client opens a file in a session.

use kiseki_gateway::nfs4_server::{handle_nfs4_first_compound, SessionManager};
use kiseki_gateway::nfs_ops::NfsContext;
use kiseki_gateway::nfs_xdr::{RpcCallHeader, XdrReader, XdrWriter};
use kiseki_gateway::ops::GatewayOps;

/// Where the results begin: after the RPC header, the status, an empty tag and their number.
const HEAD: usize = 24 + 12;

fn compound(ops: u32, results: &[u8]) -> Vec<u8> {
    let mut w = XdrWriter::new();
    for word in [0, 1, ops] {
        w.write_u32(word); // tag, minor version
    }
    [w.into_bytes(), results.to_vec()].concat()
}

/// The answer to the COMPOUND `body`, which has an empty tag, in a session of its own. What
/// it says of the session is left out.
pub async fn in_session<G: GatewayOps>(
    body: &[u8],
    ctx: &NfsContext<G>,
    sessions: &SessionManager,
) -> Vec<u8> {
    let call = async |body: &[u8]| {
        let mut w = XdrWriter::new();
        for word in [7, 0, 2, 100_003, 4, 1, 0, 0, 0, 0] {
            w.write_u32(word);
        }
        let bytes = [w.into_bytes(), body.to_vec()].concat();
        let header = RpcCallHeader::decode(&mut XdrReader::new(&bytes)).unwrap();
        handle_nfs4_first_compound(&header, &bytes, ctx, sessions).await
    };
    let mut who = XdrWriter::new();
    who.write_u32(42); // EXCHANGE_ID
    who.write_opaque_fixed(&[1; 8]);
    who.write_opaque(b"client");
    (0..3).for_each(|_| who.write_u32(0));
    let client = call(&compound(1, &who.into_bytes())).await;
    let mut begin = XdrWriter::new();
    begin.write_u32(43); // CREATE_SESSION
                         // Its number, and what it is to call its next session.
    begin.write_opaque_fixed(&client[HEAD + 8..HEAD + 20]);
    (0..17).for_each(|_| begin.write_u32(0));
    let session = call(&compound(1, &begin.into_bytes())).await;
    let mut sequence = XdrWriter::new();
    sequence.write_u32(53);
    sequence.write_opaque_fixed(&session[HEAD + 8..HEAD + 24]);
    for word in [1, 0, 0, 0] {
        sequence.write_u32(word);
    }
    let ops = u32::from_be_bytes(body[8..12].try_into().unwrap());
    let ops = compound(ops + 1, &[&sequence.into_bytes(), &body[12..]].concat());
    let mut answer = call(&ops).await;
    let done = u32::from_be_bytes(answer[HEAD - 4..HEAD].try_into().unwrap());
    answer[HEAD - 4..HEAD].copy_from_slice(&(done - 1).to_be_bytes());
    answer.drain(HEAD..HEAD + 44);
    answer
}
