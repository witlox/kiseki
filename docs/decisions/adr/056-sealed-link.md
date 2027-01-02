# ADR-056: The sealed link

**Status**: Accepted (rev 3, 2027-01-01), built over TCP. Never run on CXI. Rev 1 did not pass its review (two High, one High
for availability, seven lesser): whoever had a chunk's key could have made another client take wrong content for the right one, and the
limits did not hold or shut out others. The second look found rev 2 sound in that, and one cap that still let anybody on a shared host shut out the others
there; rev 3 has its points.

**Slot check**: the number was reserved for this (parity file, item 21b). ADR-042 §2.4.2 and §2.4.2.1 say how a client
proves its tenant on a cxi link and what protects the server before that, `I-NG25` and `I-NG26` are their rules, and
`I-NG29` says what may go over a link that is not encrypted. This ADR says what such a link is for, and builds all of it
that needs no network card. What it changes in ADR-042 is listed at the end.

## Problem

On a Slingshot network the cards speak cxi, which has no TLS. ADR-042 has a client send an envelope there first, signed
with the key of its certificate. The four limits that come before that (`cxi_pre_decode_dos_admitted`) are proven, and no
program calls them, because there is no cxi listener and nobody here has such a card.

The owner decided on 2026-12-30: the proof of the tenant and its four limits are built apart from the card, and tested over
TCP. Until somebody has run it on such hardware, the docs say "tested over TCP, never run on CXI".

A listener that checks a tenant and then serves nothing would be of use to nobody. So what comes after the envelope has to
be said too. `I-NG29` allows one thing for a client: the sealed pieces of a bucket in TrustedCompute mode, without their
keys. ADR-042 §10.1 left that open (B4, B9).

## Decisions

**L1. One thing goes over a sealed link: sealed pieces.** Every other verb stays on a connection with TLS, so nobody has to
judge verb by verb what may be seen. No key, no name of an object, no token and no request to change anything goes over it.
What an observer learns is what the theorem gives away (D12): how much, when, for which tenant, how long each piece is, and
which pieces are equal, so also that somebody reads the same content again. And who the client is: TLS 1.3 hides a client's certificate, the
envelope shows it, with the name in it. The guide says all of this.

**L2. The answer comes in two halves.** The client asks over TLS, with a new verb of the framed binding (`ReadSealedKeys`; over gRPC it is `UNIMPLEMENTED`, and on record: no client of ours would use it), for what `ReadSealed` answers, without the
ciphertext. It is judged like `ReadSealed` in every respect (ADR-042 §10.1, B2 and B3), and is on record as the same
operation. The answer has the object's id and size, and for each piece where its content lies, whether it is compressed, the chunk's
id, the nonce, the tag, the key, the length of the ciphertext, and a *seal* over the ciphertext (L3). Beside that it has a *ticket*, 32
random bytes, and the address of that node's sealed link.

The node has read the pieces for this anyway: the tag and the epoch are stored with the ciphertext. It keeps the
ciphertext under the ticket, in memory. The client presents the ticket on the link, and gets the ciphertext of all pieces, one
after another.

- A ticket is good once, for 10 s, and only for the tenant that it was given to. It is taken out of the table in one step, after
  all checks, so of two links with one ticket one gets the pieces, and the other is refused without that counting as a failure. A ticket that was good when the envelope came
  holds until the envelope is judged, for 10 s more at most. One that nobody presented goes after its 10 s. Once it is taken, sending may last 10 s and one more for each 2 MiB.
- *Room.* What a node keeps for tickets, until it was sent or dropped, is bounded in all (1 GiB, `KISEKI_NATIVE_SEALED_ROOM_BYTES`, 256 MiB at least, so that there is room for a full answer beside one that is read slowly). A tenant gets room for an
  answer only if it then has no more than what is still free, so the first tenant cannot take all of it. Who asks (the identity, or the certificate if none was shown) and has room already gets more only if they then have no more than half of what is still free, so one asker alone has a third of the room at most, where a tenant can have half, also by reading slowly. Somebody who asks with a token and then without one is two. An answer counts as 64 KiB at least. With 1 GiB that is five full answers at once for one that asks, and eight for a tenant. The programs of a job that share one certificate and show no token are one that asks: they need more room, or tokens. The room is taken before anything is read: the lengths are in the composition. Without room the
  verb answers `UNAVAILABLE`, and the client asks again within its minute.
- Not a token signed by the node that lets any node serve the pieces: each node would judge and read again, and a piece that
  is being sealed anew (`I-K6`) would have another tag than the client was told.

**L3. The link is trusted with nothing, also not by who has the chunk's key.** That a piece opens does not show that it is the right one. AES-GCM
holds only against who does not know the key: with the key one can choose almost all of a ciphertext freely and still meet a given nonce and
tag. Everybody who may read an object may have the keys of its chunks. So the first half has a seal over each ciphertext: the
tag of AES-256-GCM over no content and the ciphertext as the data that goes along, under a key that the node makes for
this one answer, random and derived from nothing, and sends over TLS; the nonce is the piece's place in the answer, so pieces that change places do not pass either. Only the node and this client know it. The client bounds each length and their sum before it takes memory,
and checks the seal before it opens anything. A chunk that was forged where it is stored passes, as in B8. So who can write on the wire can keep a client
from its content, and nothing else, and the server need not prove on the link who it is.

Who sees a ticket on the wire, and relays the envelope or takes the connection over, gets ciphertext that was on the wire already.

**L4. The envelope.** It is the first thing that the client sends, as ADR-042 §2.4.2 has it, with the lengths in front, and its nonce is the
first ticket:

| Bytes | What |
|---|---|
| 1 | version, 1 |
| 4 | length of the chain |
| 4 | length of the signature |
| 4 | length of the name |
| 8 | when it was made, ms since 1970 |
| 32 | nonce: the ticket |
| | the chain (each certificate behind its length, 4 bytes), the signature, the canonical name |

All numbers are big-endian. The signature is ECDSA on P-256 with SHA-256 over what §2.4.2 says. The server goes through these steps, and
the first that fails ends the connection:

1. the version and the 52 bytes after it, and whether the nonce is a ticket that is still good. If not, nothing more is read. That costs a look into a
   table, and no signature;
2. the four limits (L5), by the lengths alone;
3. the rest, and then the limits once more, now with a place for the check taken in the same step;
4. the chain: by the cluster's CA and its revocation list, with the verifier of the TLS listener beside it, which also
   refuses what is no client certificate;
5. the name: the one canonical tenant name in the certificate (`I-NG21`), equal to the one in the envelope, and the tenant of the ticket;
6. the time: not more than 30 s from the server's clock;
7. the signature, by the certificate's key. A key that is not on P-256 is refused, and the client says so before it asks for anything: certificates with RSA cannot use a sealed link.

Then the ticket is taken and the pieces are sent. A ticket is known to one node and is good once, so an envelope cannot be replayed, at this node or at another, and no list of nonces is kept. The
server answers one byte before the pieces: 0, *taken*; 1, *not now* (too many attempts, no place for a check, too many links), which leaves the ticket as it is; 2, *unknown*: there is no such
ticket, or not any more, and another one can do; or 3, *refused*: this client is not served. Who was refused is read from for half a second more, or the answer could be lost with the connection.

After the last byte the client may present the next ticket of the same tenant on the same link, 32 bytes, for
as long as the certificate is valid. One that is not good closes the link, and if it is another tenant's it is not taken by that. A link without a ticket for 10 s is closed too, and the client
then opens a new one, with its ticket as the nonce. It does the same if an open link does not answer within 3 s.

**L5. The four limits** (`I-NG26`, §2.4.2.1) are asked as one question of the proven function, with the numbers of this moment:
attempts of that source in the last 60 s before this one, the three lengths, whether the source is parked, and how many signatures wait. The second time the attempts are
those of the first time, or others that came since would count against this one.

- A *source* is an address and the tenant that the ticket was given to. An address alone would let anybody on a shared host shut out everybody there. Who has no ticket is no source:
  it is turned away in step 1, and can park nobody. On cxi the address is the card's.
- At most 100 attempts in 60 s, a setting. Ten failures one after another (an envelope that stays incomplete, or fails in steps 4 to 7) park the source for 60 s. A success sets that back to zero. What the first question refuses is
  no attempt, or a source that asks again every second would never come back.
- Steps 4 to 7 cost the time. They run on the threads that the node has for blocking work, 16 at once, and at most 64 more wait.
- Lengths are added without wrapping, and the name has at most 1 KiB.
- The table of sources has at most 100,000 entries, and only who had a ticket is in it. An entry stays for the longer of the window and the parking time. If it is full, the oldest
  that is not parked goes. An IPv6 address counts by its first 64 bits.
- Before all of that: a connection has 1 s to send the first 53 bytes. Of those that have not there are at most 32 for an address and 256 in all, and then the oldest goes and the new one is taken, so who says nothing shuts out
  nobody. One with a good ticket counts for its source from then on, and no more for its address; it has 5 s for the rest. A source has at most 32 links (`KISEKI_NATIVE_SEALED_LINKS_PER_SOURCE`).
  Who is turned away before they count for a source stays among the 32 and the 256 until the connection is closed.

**L6. Configuration.** A node opens a sealed link only if `KISEKI_NATIVE_SEALED_ADDR` names an address, and only if the
cluster has TLS: without a CA there is nothing to check an envelope against, and the node does not start. What clients are told is that address, or
`KISEKI_NATIVE_SEALED_ADVERTISE` if it is set; if the first names no host the second has to be there. So the link can be on the fast network and TLS on another.
The limits have the settings that §2.4.2.1 names, and a node does not start with a value that it does not understand. A node without a sealed link answers the new verb with `FAILED_PRECONDITION`.

**L7. The client.** `kiseki-client get BUCKET/NAME [FILE] --decrypt-here --sealed-link` asks for the two halves. Without a
sealed link at the node, or if the link refuses it, the command ends with an error: it does not go back to TLS in
silence, as in §10.1 B7. At "not now" it presents the same ticket again while that is good, and then asks anew, within the minute that each answer has. A node that sends more slowly than it may is given up on, and the client asks anew. The files of its certificate are read again for 10 s if they do not fit together, as one may be replaced before the other; after that the command ends. The guide says that the limits are for each host and tenant together: a host
where a hundred programs read at once needs higher ones, and the node more room.

Without such a card there is little to gain: the seal is a pass over the ciphertext at each end, as TLS is. Measured in memory on one machine (release build, 2027-01-01, 64 MiB, median of 15): 6.5 ms at each end, in pieces of 1 MiB as in one of 64 MiB. To encrypt the same once, in records of 16 KiB as TLS has them, took 16 ms, with a fresh buffer and nonce for each record, which a TLS library may do better. The link is for cards that have
no TLS.

**L8. On record.** The first half is on record as `read-sealed`, always, with the bytes whose keys it gave (§10.1 B6). The second
half is the delivery of that answer, and leaves no record of its own. An envelope that fails from step 5 on, so with a certificate of the cluster's CA, goes to the audit log as
a security failure, like a certificate that a TLS listener refuses, and so does a ticket that a link of another tenant presents. What fails before is only counted, by reason, also who says nothing (`silent`) or was pushed out by newer ones (`pushed_out`): a stranger could fill the audit log otherwise.

**L9. What a card adds.** The checks take a stream of bytes and a source, and know nothing of TCP. A cxi listener has to
give them both, and to use the card's own key for the cluster (§2.4.1). It is not built. The docs say "tested over TCP, never
run on CXI".

**L10. What was recorded on the wire stays openable.** Such a link has no forward secrecy. Who records it, and has the key of a chunk or gets it later, opens that chunk also after it was sealed
anew, deleted or shredded. `I-K5`, ADR-042 §10.1 B8 and the warning of `kiseki-admin client-keys accept` say so.

## What this changes elsewhere (G71)

- `theorem.md` Ax-C: a link that is not encrypted need not authenticate its server if each piece is authenticated from an encrypted one. `I-NG29`, and the bindings of `NativeGatewaySemantics`: a sealed link over TCP is one like the RDMA ones. `I-Auth1`, `I-K13`, `I-Auth5`: the
  envelope beside mTLS. `I-NG25`: every sealed link, and the ticket in place of the filter of nonces. `I-NG26`: what a source is, and that a look for the ticket comes first. `I-NG7`: the second half is no request. `I-K5`: L10.
- ADR-042 §10.1 B3, B8 and B9: pieces and keys may come apart. §2.4.2: a fixed layout in place of postcard, which does not give the lengths before it is parsed; a ticket as the nonce; an audit event for refusals only, as on the other
  listeners. §2.4.2.1 and §12.1: no label for the source, since an address is never in a metric, and no reason for a replay, which now shows as an unknown ticket. §10.1 B4: a binding without encryption gets the keys first, over TLS, and then the pieces by ticket. That section said that a ticket protects
  nothing; this one holds a place in a node's memory and proves that who connects has been served.
- ADR-059 D6: a row for the new verb. `native-gateway.feature`: the three scenarios of §2.4.2.1. `docs/install/storage-nodes.md`: RSA certificates cannot use the link.
- The parity file's item 21b had another design, on the TLS listener. This one replaces it.

## Not decided here

Writing over a sealed link (who seals would need keys to seal with); server-to-server chunks over cxi (`I-NG29` allows
them, the fabric has TLS); choosing the link without being asked.
