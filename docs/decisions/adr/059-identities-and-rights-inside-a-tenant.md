# ADR-059: Identities and rights inside a tenant

**Status**: Accepted (rev 4, 2026-12-26), as a design. Which steps are built is in the parity file. Gate 1
did not pass on rev 1 (17 findings) nor on rev 2 (12). It passed on rev 3, for steps 2 and
3 on condition of text changes, which rev 4 has (parity file, "Gate 1 of ADR-059").

**Slot check**: no ADR title covers identity or rights below the tenant.
ADR-058 owns the S3 access key, which names a tenant and goes on doing so.
ADR-013 rules POSIX ACLs out and ADR-014 bucket policies; the owner overrode
both on 2026-12-26, and each has an amendment that points here. ADR-042 owns the
native API's certificate, ADR-038 the pNFS handle, ADR-025 the storage
administrator's API; none is changed in what it decided.

## Problem

Whoever holds a credential of a tenant reads, changes and deletes all of its
data, over every protocol. No request says who is asking, no object says who may.

## Decisions

### D1. One requester, one decision, no way around it

Each operation of the gateway takes a **requester**: tenant, identity or none,
and whether it is the tenant's admin. The type has no default and no constructor
that says "internal": it is made at a listener, from an authenticated credential,
and nowhere else. A surface that has no requester does not compile.

The gateway asks the decision, not the surface. A surface translates the answer
into its protocol. An operation that is not in the table of D6 is refused.

The decision is one pure function in `kiseki-common`, on top of a verified
kernel: what an entry of a list does to the verdict so far, what a statement of a
policy does, and how lists, policy and the admin's office make the answer. The
bridges prove `I-Acc4` of it, that a policy never permits more among it.

Work of the node itself (hydrating, repair, migration, views, a flush that nobody
waits for) is no request. It uses the stores and not the gateway's operations, and
shows nobody anything. The one exception are bytes that somebody wrote and the
server has not stored yet: they keep their requester (D6).

**An id is not a way in.** Several calls name an object by its id: the native API's
Get, Head and Delete, an S3 key that looks like an id, and an NFS handle. An id
counts only while a name leads to that object now, and the request is judged by that
name, as the pNFS data server does today. So a version that was replaced cannot be
read by whoever remembers its ETag. What has no name cannot be made any more: a
native put or completion without a name is refused (`InvalidArgument`), the
S3 lookup of a key as an id goes, and READDIR shows no ids.

*Objects without a name that are there from before* (the native API made them) are
acknowledged data, so nobody but their tenant may end them. Before step 3 the tenant's
admin gets a call that lists them by id, gives one a name, or removes it; giving a name
is judged as making a new object there. Until then nobody reaches them and nothing
removes them. Versions that were replaced have no name either, and nothing in a row says
which of the two it is. So that list has both, with size and time, and says so: naming a
replaced version brings it back. *(Amended 2026-12-30, ADR-040 D12: a row says now that
its object was replaced. The tenant's own write ended it, so it leaves by itself after
`KISEKI_REPLACED_KEEP_S`, 300 s by default; until then it can be brought back. What never
had a name stays until the admin removes it.)* Removing one is the second thing that an admin may do by
office (`I-Acc10`); nobody reads by it.

### D2. What an identity is and where it comes from

`(issuer, subject, groups)`, from the tenant's own provider (owner). Kiseki
stores none. An identity is named in a list by issuer and subject, a group by
issuer and name, so two providers of a tenant cannot speak for each other. An issuer
is an `https` URL without `?` and `#`, or is refused; the name `certificate` is kept for D3.

**A provider** is a setting of the tenant that its admin makes (`I-Auth6`; no
cluster admin): issuer, audience, signing keys, the claim that has the groups
(default `groups`), and claims that must have a given value. At most 8 a tenant.

- A token must be signed with RS256 or ES256 by a key of the provider, name its
  issuer exactly, have its audience in `aud`, and have `exp` and `sub`; `nbf`
  counts if it is there. Clocks may differ by 5 s (A-Acc3). HS256 is not taken: it
  would put a secret that can make tokens into the cluster. The switch that skips
  the check of the signature is removed from the code, not only from the settings.
- Audience is mandatory. Without it a token that somebody gave to any other
  service of the same provider would work here.
- *Claims that must have a value* are for providers that serve everybody, such as
  a public one: "every identity" in a list means everybody whom the provider
  vouches for under these conditions.
- **The tenant is never taken from the token.** It is named by the certificate
  (native) or by the request for a key (S3), and then the token is checked against
  that tenant's providers only. So a provider that two tenants have in common does
  not carry anybody across, and a tenant that enters another one's provider gets
  nothing by it.
- **Signing keys are put in by the tenant's admin.** The cluster does not fetch
  them from an address that a tenant names: that would let a tenant send requests
  from inside the cluster's network. `kiseki-admin identity-provider sync` fetches
  on the admin's machine and sends the keys. Where the cluster's operator permits
  hosts (`KISEKI_IDP_FETCH_HOSTS`, empty by default), nodes fetch from those, over
  TLS, without following a redirect, at most 64 KiB, every hour and at most once a
  minute for a key id that is unknown. Between fetches and when the provider is away
  the last good set counts (F-Acc1). Nobody is let in for want of keys.

Keys that the cluster fetches become part of the settings through the control plane, as
those that an admin enters do. The group's leader fetches; the other nodes learn the set
from their copy. So there is one set, with one history. A key that the admin has removed is
remembered by its id and by what it is, for the tenant, so also when the provider is removed
and entered again. A fetch does not bring it back, though the provider may still publish it,
and the admin has to say so to bring it back. Removing a key is never refused: a provider may
be left without any, and once no more can be remembered nothing is fetched any more. A fetched
answer without a usable key is a failed fetch and not an empty set; a key that can check no
signature is not usable.

*As built* (step 4d). `KISEKI_IDP_FETCH_HOSTS` is a list of `host` or `host:port` (443 if none is
named), without patterns, and `KISEKI_IDP_FETCH_CA` a PEM file of authorities beside the public ones.
The address of the provider's key set, which the provider itself says, has to be on such a host
too. Each host has at most 8 questions at a time, so one that does not answer holds up its own
tenants only.
- *When.* The leader looks at each tenant every hour, or 5 minutes after a fetch that failed. A
  node that sees a token with an unknown key asks its own copy first, then the leader
  (`RefreshProviderKeys`, node to node; it names the tenant and no provider), at most every 5 s
  for a tenant; the leader asks the providers at most once a minute for a tenant.
- *What the client is told.* So for up to a minute nobody can say whether a key exists: such a
  token is answered with "unavailable, try again", and only one that the providers were asked
  about after it came is refused. Nobody is let in either way. A tenant's providers are asked
  together: as long as one of them does not answer, also a key that another one no longer has
  is answered with "unavailable".
- *An admin's change goes first.* What an admin changed while a provider was asked stays, and
  one that does not say what it replaces is made again if a fetch was quicker.
- *In the audit log* a fetch that changes something is an act of the node; one that changes
  nothing is not there.

**What ends when.** *A signing key that is removed*, by an admin or because the provider no
longer publishes it, ends what **that key** vouched for and nothing else: each key gets a
number when it comes in, which tokens and sessions carry and which is compared with the
present set at each use. It is not the key's id: another key may come under the id of one
that went, at once or later, and what the old one vouched for must not count for it. Providers
change keys as a routine, and that must not log everybody out. *The epoch* is a number
that each provider has. Changing the audience, the claims, which claim has the groups or
the group prefix, removing the provider and "end all sessions" raise it. Both are counted
for the tenant, so they never fall, also when a provider is removed and put in again. What
was vouched for under a lower epoch does not count (D4). "End all sessions" for the tenant
also binds a provider that is entered later. A tenant that never had a provider has nothing
to end, and stays one that never had.

**Two admins.** Whoever puts a provider in the place of one that is there names the change
that they saw, as with a list (D8). Else a condition that the other one added would be gone
without a word.

**What of a token cannot be read is not passed over** (step 4). Groups that are no list of
names, or that the provider says are to be fetched elsewhere, refuse the token: an entry that
denies something to a group must not be escaped by belonging to too many. A token without a
key id is refused, since what ends with a key is told by it. So is one that is no ID or access
token by its `typ` or has `events` (word of a logout is signed with the same keys), and one
that is bound to a key or a certificate (`cnf`), since nobody here checks who holds that.

Provider settings are tenant data (`I-Acc8`): sealed under the tenant's key
before they are proposed to the control-plane group.

### D3. How each surface learns the identity

| Surface | Credential | Identity |
|---|---|---|
| Native API over gRPC, FUSE, SDK | tenant certificate **and** the token in each request's metadata | the token's. No token: unidentified |
| Native API, `tcp_framed` | tenant certificate **and** the token in the first frame of a connection, and again before it expires | the token's. No token: unidentified |
| S3, short-lived key | signature with a key from D4 and its session token | the one sealed in the session token |
| S3, access key of ADR-058 | signature | none: unidentified |
| S3, tenant certificate alone | certificate | none: unidentified |
| NFS, pNFS data server | tenant certificate | none |
| NFS, pNFS data server | certificate with a pass, made from a token (step 8) | the one sealed in the pass |
| Any but NFS, certificate with `OU=tenant-admin` | certificate | the tenant's admin, named by the certificate's subject (CN), issuer `certificate`. Without a CN it is no admin's |
| Plaintext listener (outside production) | nothing, or on the native API a token | none: unidentified, or the token's |

- A token that is there and does not hold is refused with "unauthenticated". It
  is not served as unidentified: whoever sends a wrong token has made a mistake that
  must not be answered with other rights.
- *On the wire* (step 4b): over gRPC `authorization: Bearer <token>`. Anything else in
  that header, or two of them, is a token that does not hold. Over `tcp_framed` a frame
  with the verb `show_token` and the token as its bulk. It counts for every frame after it
  until the next such frame, and each request asks for itself whether the token holds. So
  there is no state "logged in" that could outlive the token.
- A tenant's admin certificate and a token are two identities. A request that shows both
  is refused.
- A node that cannot tell now whether a token holds (its copy is too old, or a key that it
  does not know could not be asked about since the request came) answers "unavailable" and
  not "unauthenticated": the token may be good.
- `AUTH_SYS` uids and gids are claims. They are read for the protocol's sake and
  decide nothing.
- **A token that is missing is served as unidentified.** The server cannot know that there
  is one. So leaving it out must never gain anything: an unidentified request gets only
  what is given to **anyone** (D5), and **every entry that denies applies to it, whomever
  it names**, because it cannot show that it is not meant. The same goes for policies. Then
  whatever an unidentified request may do, every identity of the tenant may do too
  (theorem `unidentified_least`).
- The check of a signature is kept in memory by the token's hash until the token
  expires, with the epoch and the key id that it was checked under. Both are
  compared at each use. Each tenant has 4 MiB for it on a node, and starts anew when that
  is full, so that nobody's tokens take another tenant's room. It goes with the tenant's key.
- *The certificate has to hold at each request too*, on the native API as on S3 (step 4b): a
  connection can stay open when its time is over, and an admin's office must not. So a mount
  leaves a connection 30 s before its certificate expires, and opens the next one with the
  certificate that is there then. Who uses the gRPC binding has to do the same.
- **A request that a node passes on to another** is judged by the node that has the
  client. What it then sends is the append to the shard's leader, which carries what
  was judged (the list for a new object, the file that was expected) and goes over the
  fabric's TLS; `LogService` takes it from storage nodes only. The older way, sending
  the client's whole request on, is removed: the other node could not tell who asks.
- A FUSE mount has one identity, that of the token file it was started with; it
  reads the file again before the token expires. Every local user who reaches the
  mount acts as that identity, so a mount that others may use is a grant by whoever
  mounted it.
- *As built* (step 4c): `kiseki-client mount --token-file`, only with TLS. The client reads
  the file every 10 s and shows a new token on each connection before what comes after it. A
  token of another issuer or subject is not taken, and the mount keeps the one it has. If
  that does not hold any more, programs are told "permission denied". What a program has
  written already waits up to 30 s for the next token. After 300 s without one that holds
  the mount drops what it has read and answers with an I/O error (`I-CC12`), and opens again
  within 30 s of a good token. That the tenant's keys were destroyed is told also to a client
  whose token does not hold, by its certificate: nobody has an identity in such a tenant.
- The client library sends no token over the gRPC binding yet. Nothing in the tree uses it
  with a token, and a constructor that took any connection could send one in the clear.

**NFS gets both** (owner, 2026-12-26): a certificate that is made from a token, as
D4 makes a key, and Kerberos (RPCSEC_GSS). Both belong to the RPC layer, below the
version, so each serves NFSv3 and NFSv4 alike. The certificate is built first: it
needs no server run by the tenant, and gives one identity per mount. Kerberos gives
each user of a mount their own, and NFSv4 asks servers to implement it (RFC 8881).
Each gets its amendment here before it is built, the Kerberos one with where a
tenant's service key is kept, how a principal's groups are learned, and what
implements GSS (ADR-043 leaves MIT Kerberos and Heimdal out). A request that shows both has
to show one identity, or it is refused. **Until then an NFS client is unidentified** and
does what lists give `anyone`, which is nothing unless the tenant's admin has
said otherwise. That is safe and a restriction, and is documented as one.

#### NFS: a certificate made from a token (amendment for step 8, 2026-12-28)

*What the Linux client does* (read in the source of Linux, `mount.nfs` and the TLS helper `tlshd`,
2026-12-28; not tried): it opens TLS only after a call in the clear, a NULL with the flavor
`AUTH_TLS`, is answered with `STARTTLS` (RFC 9289 §4.1). For NFSv3 it sends the MOUNT calls in the
clear all the same. It has one client certificate for the machine, or one for each mount from a
keyring. It reads it at each handshake and sends it whatever authorities the server names. When a
connection ends it connects again, at once.

1. **The opening.** A connection to a listener with TLS begins with a TLS ClientHello, or with
   calls in the clear. In the clear are answered: NULL of NFS and MOUNT, and MNT and UMNT, from what is
   the same for everybody; and one NULL with `AUTH_TLS`, with `STARTTLS`, after which the handshake
   follows. Any other call is answered with `AUTH_TOOWEAK` and ends the connection. Inside TLS,
   or on another call than NULL, `AUTH_TLS` is `AUTH_BADCRED`. A call in the clear is one fragment of at
   most 1 KiB. Nothing that came in the clear counts after the handshake. The pNFS data server does the
   same without MOUNT. *Before step 8 a listener with TLS took only a ClientHello, so no Linux client
   could mount from it.*
   *What is left:* somebody on the path can put another handle into the answer to MNT. The client then
   works in another directory of the namespace, with its own rights.
2. **The certificate is the client's own**, signed by itself with a key that never leaves the
   machine. In it is a **pass**, as a URI among its alternative names, `kiseki:nfs:v1:<pass>`:

   ```text
   pass = version ‖ tenant ‖ nonce ‖
          AES-256-GCM(key = HKDF(tenant root, "kiseki/nfs-pass/seal/v1"),
                      aad = version ‖ tenant,
                      { SHA-256(SubjectPublicKeyInfo of the certificate), and what a session of D4
                        has: id, issuer, subject, groups, expires, signing key's id, epoch,
                        version of the tenant's settings })
   ```

   TLS shows that whoever connects has the private key, and the pass says whose that key is. So a
   pass that is read by somebody else is of no use to them. No authority is made, the CA of the
   cluster signs nothing and could not (I-T4), and nothing is stored. A pass is no session token and
   the other way round: their sealing keys differ.
3. **Who gets one.** A verb of the native API, `GetNfsPass{public key}`, for a tenant certificate
   and a token, which are both needed there already. The node asks the control plane for the tenant's
   settings **now**, as in D4. A pass lives 1 h unless the caller asks for more or less, from 15 min
   to 12 h, and never longer than the token. It is recorded in the tenant's audit log before anybody has
   it, as a session is, and is at most 4 KiB. A tenant may ask for 256 at once at a node. An admin's certificate gets
   none. The key is not shown to be the caller's: a pass for somebody else's key lets that one act
   as the caller, which the caller could have them do anyway.
4. **Which certificate is taken.** Only on the NFS listeners and the data server's:
   - One with any URI that begins with `kiseki:nfs:` is taken **by its pass only**. It has exactly one,
     of `v1`, and no other name or role that this project gives a meaning, or it is refused.
     The handshake checks with the same code as always that its private key signed, and nothing else
     of it. After the handshake, before the first call is read, the pass is judged: the tenant in it is
     compared with the listener's before any key is asked for, then the seal, the public key, and whether
     it counts. The requester is made from the pass alone.
   - Any other has to be of the cluster's CA, as before, and is unidentified. *That holds for one
     with `OU=tenant-admin` too*: every process that reaches a mount would have the admin's office. Its
     own end counts at each call, as on the native API and S3.
   - A refused pass is never served as unidentified. No session is resumed: the server gives no
     tickets.
5. **At each call** the pass is judged again, in the order of a session (D4): its time, the epoch and
   the signing key against the node's copy of the settings; if it was made under newer settings than
   the copy, the control plane is asked first.
   - *If the node cannot tell*, the connection stays and the call is answered with "later"
     (`NFS4ERR_DELAY`, `NFS3ERR_JUKEBOX`). Until it could tell once, it keeps only the beginning of a
     call, and does none of it.
   - *If it does not count any more*, the call is not executed and the connection ends, 5 s after that
     is known: a Linux client connects again without any delay, and with the same certificate until there
     is a new one. A pass that does not count when the connection opens ends it the same way.
   - *Before it ends by itself*: in its last minute the server ends the connection at a moment when no
     call waits, so that the next one brings the renewed certificate. At the last second it ends
     whatever is asked, also a NULL, and if nothing is asked.
   - *How it ends*: after the answer to the call before, with `close_notify` and the end of the stream,
     and what still arrives is read and dropped for up to 2 s. Never with an alert of an error,
     which Linux reports to programs as "permission denied", and never by a reset, which can
     take an answer away that was sent. A removal or rename that is sent again after its answer
     got lost hears that answer over NFSv4 (point 6). Over NFSv3 it is told "no such file", as it
     is today when a connection breaks.
   A mount whose certificate is not renewed waits, as for a server that is away; `soft` gives errors.
   What the kernel holds in memory stays there (D11).
   What a client had written before its pass was withdrawn, and the server took, is stored (D6): it was
   judged when it came.
6. **State of NFSv4 belongs to who made it**, by issuer and subject; what an unidentified requester
   made, to the unidentified. For others a session is `BADSESSION` and a client id `STALE_CLIENTID`, as
   if it did not exist. (RFC 8881 has `CLID_INUSE` there. Linux gives up the mount on that, for example
   on a machine that gets its first pass, and it tells that the id exists.) A lock is of the file, the
   client id and the owner that the client names. An open is of whom it was made by, but a READ or WRITE
   with a stateid that is not known goes on being taken: each is judged by who sends it, and the
   stateid gives nothing. A layout belongs to nobody: the data server judges each READ by its own
   connection. New groups in a new token are the same identity.
   *Locks (built in 8b).* Before, a lock had no file, so a range in one file locked the same range in all
   of them, for everybody, until the server started again. A lock is POSIX's: of a range of one file, for
   one owner of one client, whose later locks and unlocks replace what it held there. It holds on the node
   that gave it, as before. It ends by `LOCKU`, with the file's CLOSE, when the client goes or starts
   again, and when somebody wants it and its client has said nothing for 90 s, the lease. Until somebody
   wants it such a client keeps it, for at most a day, so that a machine that slept does not lose it for
   nothing. No lease runs out while a call of that client is being done. Then the whole client is forgotten, and it learns so by `BADSESSION`. Whoever is refused is
   told the range and not whose it is. Nothing from before a restart can be claimed (`NO_GRACE`).
   A file that a client opens again for the same owner stays one open, whose number grows: Linux counts,
   and gives the locks up otherwise. OPEN says that locks are POSIX's (`OPEN4_RESULT_LOCKTYPE_POSIX`),
   without which Linux refuses every `fcntl` lock itself.
   A call has a number in one of the 8 slots of its session, and is done once: a client that had no answer
   hears the first one again, up to 4 KiB. A longer one is given and not kept, also if the client
   asked for that; asked again, the server says so (`RETRY_UNCACHED_REP`). So a LOCKU that is sent again cannot free a later lock, and a
   removal that is sent again is not told that there is no such file.
   The clients of one identity, and those of all requesters without one together, are at most 16384 on a
   node; for one more, the longest silent of those that never had a session goes, and a client that starts
   again always has a place. They share a budget of 1048576 parts for open files, owners of locks, locked
   ranges and kept answers, each of which is one part and one more for every 128 bytes of its name or
   answer. One identity has at most 16384 locked ranges in a file, and an unlock that would split one at
   that limit is refused. The name of a client or an owner has at most 1024 bytes (RFC 8881 §3.2), and a
   client 4 sessions. At a limit the server warns in its log.
   *What stays:* machines without an identity have one budget together, so one that has a certificate of
   the cluster can keep the others from locking and opening. A pass gives each identity its own.
7. **One machine, one identity**, or one for each mount with a keyring. Whoever reaches the mount acts
   as it, as with FUSE. A second mount without `cert_serial` acts as the first. `AUTH_SYS` still decides
   nothing. But the numbers in it are the client's own names for its users, so what the list shows as the
   requester's own is shown over NFSv3 with the uid of the first call of the connection that is not
   root's. Linux makes the first calls of a mount as root, so until then it is shown as root's, and
   to root.
8. **The client's tool**, `kiseki-client nfs-certificate --token-file F --out DIR`, makes the key once
   (mode 0600) and writes the certificate (mode 0644, as `tlshd` expects), and with `--renew` a new one
   when a third of the time is left. It does not take a token of another issuer or subject, as a mount
   does not, also when it is started again: `nfs.who` beside the certificate says for whom it is, since the
   mount outlives the tool. It does not replace a key that is there, and refuses one that others can read
   or that is another user's: whoever put it there would have the certificate too. Each certificate is for the
   key that is there then. With
   `--seconds N` it asks for a pass of another length. A new file takes the old one's place in one step.
   The files are `nfs.key` and `nfs.crt`. A mode for keyrings, with an identity for
   each mount, is owed. FUSE has one for each mount already, and Kerberos (step 9) for each user.
9. **Limits against floods.** An address has 64 places for connections that are being opened, as in D4.
   The part in the clear has 10 s, the handshake 20 s (Linux allows it 10). *Amended after the review of
   8c:* anybody gets through the handshake with a pass that they made up, so the place is kept until
   the pass has been judged. A refused one waits its 5 s in one of 64 further places of its address; where
   none is free it ends at once. While a node cannot judge passes, new ones have those 64 places, and it
   tries again every 10 s. A call that has begun has 60 s to arrive, and its answer 60 s to be taken.
   Memory for a call is taken as it arrives. A refusal is in the log with the address and the reason, at
   most once in 10 s, and without the pass (`I-Acc8`).
10. **Names in the server's certificate.** Linux checks the data server by its **address**. So with pNFS
    a storage node's certificate needs the address as an `iPAddress` name. A node whose certificate
    lacks it says so when it starts.

*What else changes with this.* ADR-038 §D4.1 (no new trust roots; both listeners by the cluster's CA) and
ADR-042 §1.1 (one more verb) get an amendment, and `I-Auth1`, `I-Auth5`, `I-K13` and `I-PN7` say that
an NFS client's own certificate counts by its pass. RFC 9289 differs in two places, on purpose: it
asks for a check of the certificate's path (§5.2.1), where here the seal is what is checked; and it says
that who the TLS peer is does not say who the RPC user is (§4.2). Here it does, since `AUTH_SYS` proves
nothing. The server speaks the ALPN name `sunrpc` if the client offers it.

*Limits.* A pass outlives the tenant certificate that it was fetched with, by up to 12 h, and no
revocation list names it. To shut out one machine, the tenant's admin ends all sessions of the provider,
as with S3.

*Alternatives.* A certificate signed by an authority of the tenant's, whose key is made from
the tenant's root: each node could sign as that authority, and the names in the certificate would be
in the clear on the client's disk. The token itself in the certificate: it can be used over the
native API by whoever reads the file, without the private key.

*Slices.* 8a the opening; 8b locks and the state of NFSv4; 8c the pass, its verb and its check;
8d the tool, the uid, the guide and a scenario on a cluster.

#### NFS: Kerberos (amendment for step 9, 2026-12-28; after gate 1, two readings)

*What the Linux client does* (read in the source of Linux and of nfs-utils, 2026-12-28; not tried):
the kernel asks a helper, `rpc.gssd`, for a security context for each local user. **The helper makes
it over a connection of its own, in the clear**, by a NULL call with the flavor RPCSEC_GSS, also if the
mount has `xprtsec=mtls`. It hands handle and keys to the kernel, which uses them over the mount's
connection. The service that it asks a ticket for is `nfs@<server's name>`. A machine that has a keytab
makes the state of NFSv4 (client id, session) under a principal of its own, with `krb5i`, whatever `sec=`
the mount has; one without does that with `AUTH_SYS`. Users then work in that session, each with their own
context, over one connection.

1. **Kerberos says who somebody is, and the certificate says which tenant.** It is an addition to TLS
   and no replacement (`I-Auth1`): a call with a context is done only over TLS, on a connection with a
   certificate of the tenant or with a pass. In the clear only the making of a context is answered:
   a NULL of NFS with RPCSEC_GSS_INIT, of at most 64 KiB, beside what step 8 answers there. The handle
   that it gives is of no use without the keys of the context and a connection with TLS. On a listener
   without TLS, which production does not have, a context is refused. This is the one thing that came in the
   clear and counts later, an exception to point 1 of step 8: what protects it is the ticket.
   - *On a connection with a pass* the ticket has to name the same identity as the pass, by issuer
     and subject, or the call is refused with `AUTH_TOOWEAK`, and the connection stays. The groups are
     then those of the pass. *A machine that has both a keytab and a pass* begins its state as itself; with
     that answer Linux gives Kerberos up for it and goes on with the pass.
   - *A call that shows a context that does not hold* is refused (`RPCSEC_GSS_CREDPROBLEM`, by which Linux
     makes a new one). It is not served as unidentified, nor as the pass. A call with `AUTH_SYS` is
     whom the connection shows, as before.
2. **The realm belongs to a provider.** `(issuer, subject)` has to be the same person over S3 and over
   NFS, or a file made over one is not theirs over the other. So the tenant's admin states a realm *of a
   provider* that is entered, and with it how a principal is written as a subject: `name@REALM` or
   `name`. A token of that provider names the same person only if its subject is that text. For providers
   whose `sub` is something else (most), the admin can name the claim that has it (`subject_claim`,
   default `sub`).
   *That claim decides who somebody is.* It has to be one that people cannot change themselves and that
   is never given to a second person; `email` often is neither. The tool and the guide say so.
   - *Claim, realm, form and whether case counts decide whom the stored lists mean*, and an old subject can be somebody else's new
     name. So a change of any of them is refused unless the admin confirms that all lists of this issuer
     mean other people from then on. It raises the epoch. The same holds for a provider that was
     taken out and is entered again: the lists stayed. How the last 32 of them named people is remembered,
     as a hash; once there are more, each provider that is entered needs the confirmation.
   - A realm belongs to one provider of a tenant; a second one with the same is refused.
   - *One person has to have one text*, or a denial of `alice` is not for `Alice`. The admin says
     whether the KDC ignores case. If it does, only names in lower-case ASCII are taken, from tickets and
     from tokens of that provider, and the server refuses a new entry or statement that names somebody of it otherwise, also if an older one with that name stays. *A machine of
     Active Directory is `HOST$`, in capitals; it then works without an identity.* Other names for
     one account have to be switched off at the KDC. **Active Directory is not called supported** until it was
     tried; what is said here of it is from memory.
   - *A mount goes on comparing `sub`* when its token is renewed, also if another claim names people: a
     provider gives a `sub` to nobody else (OpenID Connect Core §2), so what the mount has read it shows to
     the same account. (This said until 2026-12-28 that it compares whom the server names. The tool for
     NFS certificates does, since the server tells it.)
   - A provider with claims that must have a value takes no realm, and one with a realm no such claims:
     a ticket has none, so the condition could not be judged there.
   - *Every principal of the realm is "every identity"*, machines and services too.
3. **Groups are not in a ticket.** So whoever comes with one is *of unknown groups*: an entry that
   allows something to a group of that provider is not for them, and one that denies something to such a
   group is. They cannot show that it is not meant, which is the reason for the same rule about requests
   without an identity (D3). *That they are unknown is said wherever an identity is passed on*: lost on the way it would
   read as "in no group", and a denial would not hold. One entry or statement that denies something to a group shuts out
   everybody who comes with a ticket, the machines' own principals too; the tool says so when it is stored. Nothing is gained by coming with a ticket rather than with a token (theorem `unknown_groups_least`).
   Active Directory puts groups into the ticket (the PAC). To read them is owed: there is nothing
   here to try it with, and a wrong reading would let somebody out of a denial.
4. **Service keys** are what the KDC seals tickets with. The admin exports them as a keytab and enters
   it (`kiseki-admin identity-provider keytab`), for `nfs/<name>@REALM`: one name for each name under which
   clients mount, and one for each data server of pNFS, which Linux asks by its address or by what that resolves to.
   Each name is a record of its own, up to 512 names with 8 keys each, all numbered by the tenant's one counter.
   For up to `δ_Z` after a keytab was entered, a node may not know the new key yet and refuse its tickets. A new keytab adds keys; the old ones are
   removed when the longest ticket is over. They are settings of the tenant like the provider: sealed under the
   tenant's key before they are proposed to the control-plane group (`I-Acc8`), never shown again, nor given to
   a cluster admin. *Whoever has such a key can make a ticket for anybody of the realm, for this service*:
   that is how Kerberos works, and the reason that D2 takes no HS256. It gives a storage node nothing it
   does not have, since it holds the tenant's root while it serves the tenant.
   - *A sealed record does not say that it is the present one.* Whoever can write the control plane's
     store could put back a service record that was removed, and its number would count again. The same is
     true of every record of D8: the seal keeps them from being read and from being another tenant's.
   - *Two tenants have to have two accounts at the KDC*, also in one realm: with one key each could make
     tickets that count at the other. They do not count without a certificate of that tenant.
   - Only `aes256-cts-hmac-sha384-192`, `aes128-cts-hmac-sha256-128`, `aes256-cts-hmac-sha1-96` and
     `aes128-cts-hmac-sha1-96`. A keytab that has others is taken without them, and the tool says which.
     If none is left it is refused. The session's key and the keys that a client
     proposes have to be of these four too.
   - Each key has a number as a signing key has (D2): what a key that was removed vouched for does not
     count any more.
5. **What of a ticket is checked**: that a key of the tenant opens it, chosen by service, version and
   kind; that it is of the provider's realm and passed through no other; that it has begun and is not over; that it is
   not anonymous and not marked invalid; that its authenticator is by the same principal and at most 5 min
   old or ahead. A name with a character
   that is a sign in the text of a principal (`/ @ \`, or a control character, inside of a component) is
   refused, so two principals never have one text. *Tickets of other realms are refused*, also if that realm is
   trusted by this one.
   Only the key of a principal `nfs/<name>` opens tickets. A keytab can have others beside it, and who knows
   the password of a user could make a ticket for anybody with that user's key.
   *Proof of the server is given to a client that asks for it, and is not asked of it* (amended after the
   review of 9a, which tried it: `gssd` built with the `rpc_gss_seccreate` of today's libtirpc sets no flags, so it
   asks for none and takes no key from the server. Such builds are also those that try once more, below). TLS has
   proved the server before a context counts. *Without it the keys of the context are the client's*, and a copy of
   its first token makes another context with the same ones, also at another node. Nothing that was recorded fits
   there, because each call signs the handle of its context: so a handle is 16 random bytes, and no two contexts have one.
   *An authenticator makes one context at a node.* It is remembered for as long as it could count: 5 min after the time in it, which can be 5 min ahead (at most
   262,144 for a tenant, then the oldest is forgotten). A copy gives nobody the rights of its owner, who alone knows the keys,
   but many copies would push out the contexts that the owner works with (point 10).
   *Every refusal that is about the ticket has the same answer*: `GSS_S_FAILURE` with the minor status
   `KRB5KRB_AP_ERR_BAD_INTEGRITY`. It tells nobody why, and it is the one by which `gssd` gets a new ticket (for the
   machine a new login) and tries once more. Without that, a machine would go on with its old ticket until it runs out.
   A `gssd` that was built without it has to be started anew; the guide says so.
6. **How long.** A context counts as long as the ticket, and at most 12 h after the KDC gave or renewed
   it (`I-Acc9`); `gssd` then gets a new ticket. *It is checked twice.* When it is made, against what the node knows, without
   asking anybody about that ticket: whoever has a ticket and no certificate gets that far. (The node may bring its copy of the
   control plane's state up to date for it, at most once a second, and fetch the tenant's key, as it does for any request.) At its first call over TLS it is judged as a
   pass is and recorded (point 11), and it is judged again at each call: time, epoch, number of the key. If the
   node cannot tell, the call is answered with "later". "End all sessions" ends what rests on a login (`authtime`)
   before it, also renewed.
   A context is of the tenant whose listener made it, and is not there for another.
7. **The protocol** (RFC 2203, version 1; mechanism `1.2.840.113554.1.2.2`; RFC 4121 tokens). `krb5`, `krb5i` and
   `krb5p` are all taken; with `krb5` only the header is signed, and the arguments rest on TLS, without which no call
   counts. Each reply is signed. A call is taken once: its number has to be in a window of 1024
   below the highest seen and not have been seen, else it is dropped without an answer, as RFC 2203 §5.3.3.1
   says, **and the connection ends in order**: Linux does not send a call of NFSv4 again while it lasts, and
   calls overtake each other when a mount has several. A number of 2³¹ or more is `RPCSEC_GSS_CTXPROBLEM`. More than one step to make
   a context is not offered. `RPCSEC_GSS_DESTROY` ends a context that holds, over TLS, and is not answered otherwise. The signature of the header is checked before the number counts. A procedure that is answered
   to everybody is too, but not to a context that does not hold.
   Contexts are of the node that made them; a client that comes to another makes a new one by itself.
8. **State of NFSv4** (amends point 6 of step 8). A session is made by the machine and used by its users.
   So on a connection with a certificate of the tenant, a session may be used by whoever is on a connection
   on which its maker has made, bound or used it. Whoever comes first on another such connection hears
   `CONN_NOT_BOUND_TO_SESSION`, on which Linux binds it as the machine; for anybody else to bind it is `BADSESSION`. *That tells
   somebody who knows the 16 random bytes of a session's name that it exists, and nothing more.*
   On a connection that has an identity itself, by a pass, there is one requester, and somebody else's session is `BADSESSION`.
   A connection remembers the last 8 sessions that it is of.
   - **A repeated call gets its kept answer first, on whichever connection**, or "later" while it is being done. Only
     a new call is asked whether the connection is bound. Else Linux, which gives the slot back without counting
     on, sends another call under the old number, and takes the old answer for its own.
   - The slot also keeps a digest of the call. Another call under the same number is `SEQ_FALSE_RETRY`. *The digest is of
     the arguments as they are after `krb5i` or `krb5p` is taken off, without the RPC header and without SEQUENCE's
     `sa_highest_slotid`*: those are new each time that the same call is sent.
   - The data server of pNFS answers `BIND_CONN_TO_SESSION` too (amends `I-PN7`, ADR-038 and its verified list of operations).
   - An answer that is kept for a repeated call is given again only to whom it was given first.
     To another it is `SEQ_FALSE_RETRY` (RFC 8881 §2.10.6.1.3.1). *Without this, somebody at the same machine
     reads what another one was answered.*
   - Opens, owners of locks and locks are kept with who made them, and only they can change or close them;
     the machine's end ends them all. *A lock gives way 90 s after the last ticket that its owner showed
     there stopped counting*, if somebody else wants it: Linux gives a lock back with the credential of its user,
     and cannot once the ticket is over. That a ticket ended before its time (all sessions were ended, or its key was
     taken away) is found when somebody is refused the lock, and the 90 s begin then. A ticket whose context was pushed out still counts, and so does one of which the
     node cannot tell. Only locks give way; that a file is open blocks nobody.
     *At unmount* a user whose ticket is over cannot close, so the machine hears `CLIENTID_BUSY`, which RFC 8881
     §18.50 asks for. Linux tries again for some seconds and then leaves; what it had ends with the lease.
     **A lock that gave way is remembered until its client ends, frees its name or closes the file** (this changes point 6 of step 8, by which the name of a
     lock in a READ or WRITE is not looked at): READ, WRITE and LOCKU with its name are `NFS4ERR_EXPIRED`, and
     TEST_STATEID says so. Linux then fails the program's I/O. *Otherwise a program that computed for longer than
     its ticket would write beside the new holder of the lock.* The data server does not look at it: it knows no
     locks, and refuses whoever has no ticket or no right. With a new ticket a program reads there under a lock that
     it lost; its writes are looked at, as they go to the metadata server. The guide says that a program has to keep its
     ticket renewed while it holds a lock.
   - **A client of a machine without an identity is named by its certificate's key too**, where it is named by
     what can be guessed: at EXCHANGE_ID, and at the CREATE_SESSION that replaces a client. Otherwise anybody
     with a certificate of the tenant could begin a machine's client anew under its name and so end the locks of its
     users. Whoever without an identity names the 16 random bytes of a living session goes on with it, and the client is then that key's:
     certificates that are issued by a machine come with a new key each time. Machines that share one
     key are not told apart. The guide asks for a keytab on each machine whose users have tickets.
   - What a client holds counts for the maker's budget. Machines without an identity share one, as before.
   - State protection (`SP4_MACH_CRED`) is not offered; Linux goes on without. With it the machine
     could give back what its users hold; the rule above does that without a second way to act for somebody.
9. **What a client is told to use.** SECINFO, SECINFO_NO_NAME and the list in the answer to MNT name
   `AUTH_SYS` first and, if the tenant has a realm, `krb5`, `krb5i` and `krb5p`. Who mounts without `sec=` goes on as before.
   A node that cannot tell whether there is a realm answers SECINFO with "later", and MNT, which has no such answer,
   with all of them: a mount with `sec=krb5` that does not find it fails for good.
   Over NFSv3 a call with a context has no number for its user, so what is theirs is shown as nobody's;
   Linux asks the server (ACCESS) and does not judge by it. Over NFSv4 owners are names.
10. **Limits.** Making a context has a place of its address, as an opening has (point 9 of step 8), and
    ends after 10 s. *Over TLS it has neither of its own*: the connection has its place by then, and does one call at a time. A tenant has 65,536 contexts at a node and one principal 16,384 of them, as many as clients: a
    job runs on many machines. *Contexts that no call has used have places of their own*, 4,096 for a tenant and 256 for one principal; the oldest unused
    one makes way for one more. At its first call a context moves to the used ones. If those are full, the one
    used longest ago goes, of the principal that has the most. So copies of what somebody sent, which make only
    unused ones, push out nothing that works. An unused one is gone after 60 s.
11. **Records.** A context is recorded in the tenant's audit log at its first call over TLS, as a session is, but once for
    each principal, key and ticket: `gssd` makes them again and again. *So somebody who gets ticket after ticket from the
    KDC makes a record with each*, as with tokens; to put those together is for the pipeline of `I-NG7`. If it cannot be recorded, the call is
    answered with "later". What the operator's log says is that a ticket was refused and why, and no name (`I-Acc8`).
12. **Not served.** Behind a balancer that spreads the connections of one client over nodes, the context is at another node than
    the mount.

*Where it is* (ADR-043 §"What stays out"). MIT Kerberos and Heimdal stay out. The tickets, the tokens and the
four kinds of encryption are in `kiseki-keymanager`, on aws-lc-rs. The gateway knows a trait: make a
context, sign, check, seal, open. The server connects the two, as with the passes.

*What else changes with this.* `I-Auth5` loses the sentence that Kerberos is no credential of the
specification: it says who, and never which tenant. `I-Acc4` gets the rule of point 3, `I-Acc1` names the ticket.
`I-PN7` and ADR-038 get the operation of point 8, and the kernel of the data server
with them. `I-Acc9` keeps its 12 h.

*Alternatives.* **Kerberos without TLS** (`krb5p` seals the calls by itself): the usual way elsewhere. It would
be a second way into the data path beside mTLS, against `I-Auth1`, and MOUNT and the names of handles would
be outside of it. It can be allowed later without a change of anything here. **An identity of its own for the
realm** (`krb5:REALM`): nothing to configure, but a person would be two, and one's files closed to the
other. **Asking a directory** (LDAP) for groups: a service that has to be there for each request, with
credentials of its own, and groups that Kiseki would then keep.

*Slices.* 9a tickets, tokens and encryption, with the vectors of the RFCs and tickets made by MIT Kerberos;
9b the realm, its keys and the subject's claim in the settings, unknown groups in the decision, in Lean and in the tool;
9c RPCSEC_GSS on the listeners, contexts, SECINFO, the sessions of a machine and the data server's list of operations (Lean); 9d the guide and a scenario on a cluster.

### D4. Short-lived S3 keys

`POST /` with `Action=AssumeRoleWithWebIdentity` on the S3 address, over TLS only:
the call that the AWS SDKs and command line make by themselves when they are given
a token file, and repeat before the key expires. `RoleArn` names the tenant,
`arn:kiseki:iam::<tenant id>:role/identity`; anything else is refused. A session
policy in the request is refused (501), not ignored.

The answer has an access key id, a secret and a **session token**, and nothing is
stored:

```text
session token = version ‖ tenant ‖ nonce ‖
                AES-256-GCM(key = HKDF(tenant root, "kiseki/s3-session/seal/v1"),
                            aad = version ‖ tenant,
                            { key id, issuer, subject, groups, issued, expires,
                              token's iat, signing key's id, epoch of the issuer,
                              version of the tenant's settings })
secret        = base64(HKDF(tenant root, "kiseki/s3-session/secret/v1" ‖ tenant ‖
                            SHA-256(session token))[..30])
```

- The key id begins with `KT`, so it is not one of ADR-058's (`KS`). A `KT` key
  without its session token, a session token that is not among the signed headers
  (or query parameters), and one that names another key id are refused.
- The node that makes the key asks the control plane for the tenant's settings **now**,
  not within `δ_Z`: a node that has not heard that a signing key was removed must not
  make a session with it.
- It lives 1 h unless `DurationSeconds` asks for 15 min to 12 h, and never longer
  than the token that it was made from (`I-Acc1`, `I-Acc9`).
- Session tokens are at most 4 KiB, since proxies limit headers. If a provider puts
  more groups in, the exchange is refused with an error that says so; the provider's
  setting can name a prefix of the groups that count.
- The nonce is random, 96 bits. A tenant would have to be given 2^32 keys before
  that matters; the sealing key's `v1` is there to be raised.
- The exchange asks for no signature, so it is a door for anybody. The body is at most
  16 KiB and has 5 s to arrive. Only then does the request take a place among those that
  are checked at the same time, and the places are limited for each source address as
  well as for each tenant, so that nobody can lock a tenant's users out by holding them.
  The signature is checked only for a known issuer and key id. An unknown tenant, issuer
  or key is answered alike.
- Tokens and keys are written to no log.

*As built (step 5, 2026-12-27):*

- What the session token calls the version of the settings is the counter of the providers'
  record: a session whose epoch or key number is above it is of a newer one. The signing key
  is in it as the number under which the record has it, so a key that is taken away and
  entered again is another one. When the session was made and the token's `iat` are not in it:
  the epoch covers both. *Limit:* a control plane that is put back to an older state gives such
  numbers again, so a session from before could count for the rest of its time.
- The session token is base64url without padding. A cluster that is asked with one, or with a
  `RoleArn`, asks its keyserver for that tenant only if the tenant has a provider: a keyserver
  makes a tenant's first key when it is asked for one.
- A session token that no signature covers, that is in the other place than the signature
  (header or URL), or that comes in the clear is refused, not left out. So is one beside a
  key of ADR-058.
- The key is looked up again after the body was read (ADR-058 D5), so an upload that takes
  longer than its key lives stores nothing.
- An unknown tenant, issuer or key is answered alike: the node hears the latest settings before
  it looks, so what is not there then is refused. *One exception:* where the cluster fetches
  signing keys, an unknown key of a provider that the tenant has is asked about, at most once a
  minute for a tenant, and answered with "try again" in between. So there somebody can find out
  whether a tenant uses a provider that they name.
- There are 64 places for an address (a /64 network with IPv6) and 256 for a tenant. Who finds
  none waits 5 s, and is then told to try again. A place is taken after the settings were
  heard, so a wrong token has it for as long as it takes to check a signature. With an unknown
  key of a provider whose keys are fetched it is as long as that takes: whoever has four
  addresses can fill a tenant's places on a node for some seconds in a minute.
- The S3 listener takes a certificate for its tenant only, also an admin's (D3's table). So an
  admin's certificate and a session are not two identities there: the session decides.
- A certificate of another tenant than the `RoleArn`'s refuses the exchange.
- The record of a session is in the tenant's own audit log before anybody has the key. It names
  the key's id, the provider and the signing key, and not whom.

**Ending sessions.** The tenant's admin can say "nothing issued before now counts", for
the tenant or for one issuer. That raises the epoch (D2). Each request with a session
compares the session's epoch and signing key with the node's copy of the settings. A
lower epoch or a key that is gone does not count. If the session was made with a newer
version of the settings than the copy has, this node is behind: it asks the control plane
before it answers, and answers 503 if that cannot be reached. Otherwise it does not ask, so
a dead session costs nothing. For a token that is used directly, a key id that the copy
does not have is asked about at most once in 5 s for each tenant. So a removal holds
everywhere within `δ_Z`, whichever node made the session and when. Tokens that are used
directly are held to the same: a token whose `iat` is before the moment of the last
"nothing before now" does not count, nor one without `iat` once there is such a moment.
Removing a key sets no such moment.

### D5. The rights list

**Rights:** `read`, `write`, `delete`, `list`, `add`, `pass`, `rights` (D17). An
**entry** has whom it is for (an identity; a group; `every`, that is every identity of
the tenant; or `anyone`, that is every request with a credential of the tenant, with an
identity or without), allow or deny, rights, and whether it applies to the thing itself, to files made
below, to directories made below, or a combination. The first entry that is for the
requester and names the right decides; none is no. For a request without an identity
those are the entries for `anyone` and all that deny (D3). There is no entry for the
unidentified alone: they never have more than the others.

- At most 64 entries and 8 KiB.
- **What a node does not understand it does not pass over.** An unknown right, whom, field
  or version in a stored list or policy is an error, and the answer 503. Left out, an
  unknown entry could be one that denies. A new right raises the version, because an entry
  that denies everything does not speak of it.
- It is a part of the row of a file or directory in the composition store, sealed
  as the name is (`I-L7`), and moves with the row through a split, a merge, a
  rename, a snapshot and a base.
- The control plane has the **namespace's list**, sealed.
- **Inheriting** is done once, when the thing is made: its list is the creator's
  entry followed by those entries of the nearest directory above, or of the
  namespace, that are for things of its kind. A directory also gets those that are for
  files only, and hands them on without being meant itself, as with NFSv4. Otherwise what
  keeps somebody from a directory's files would end at the first directory in it
  (2026-12-27). A later change above does not change
  what is below, except through `pass`, which is asked anew each time. The client
  tool can apply a list to all that is below, as one change per object.
- **Creator's entry:** for files read, write, delete, rights; for directories all
  seven. An unidentified creator gets none: there is nobody to give it to. What it
  makes has what is inherited.
- **Directories that are only in names.** An S3 key `a/b` does not make a directory
  `a`. Where there is no directory's row, there is no list, and the nearest directory
  above, or the namespace, takes its place, for `pass`, `add`, `list` and inheriting. A
  file or a link that is called `a` is no directory and stands in nobody's way.
- **Putting a directory on a name that has something below it** decides who reaches
  those things. By making one or by renaming one, it needs `rights` on the nearest
  directory above, not only `add`. Whether something is below is asked with I-V3's
  barrier of every shard, as RMDIR does. An S3 PUT of `a/x` at the same time as
  `mkdir a` may be judged as if there were no `a`; it stores what it was allowed to
  store, and is below `a` from then on.
- **Something else on a directory's name.** A write that was judged when there was no
  directory `a`, or when `a` was a file, can reach the log after `mkdir a`. **The directory
  keeps the name.** Otherwise somebody with no more than `add` could remove a directory,
  and open what it closed. The write stays in the log and counts as replaced, as the
  earlier of two PUTs of one name does; it cannot be refused, since it may have been
  acknowledged. Only a request that began before the `mkdir` was acknowledged can meet
  this: every later one sees the directory. An S3 client that was told 200 then finds no
object of that name, since a directory is none to S3 (ADR-013). The S3 documentation says
so.
- **A row without a list** is from before step 3. It has the entries that a new object
  would inherit now, worked out at each request and not written down, and no creator. So
  whoever has `rights` on the directory, or on the namespace, decides about such rows,
  also about those that others wrote. **A rename writes it down**: the delta has the list
  that the row had at its old place, and the log gives it to a row that has none. Otherwise
  somebody who may delete a file and not read it could move it to where they may.
  On a server of one node, whose lists nobody can set (D8), a rename writes **nothing** down:
  there is nothing to protect while everybody may read everything.
- **`delete`** is asked on the object, not on its directory, unlike POSIX. In the
  view for POSIX clients this is a sticky bit that is always set. Somebody who has
  `rights` on the directory can therefore not remove what others have put there
  without being given `delete` by inheriting; a namespace's owner gives it to
  themselves for things made below, and the creator's entry of a directory does.

**The log keeps the list** (`I-Acc7`). A Create delta says which list the object
gets **if it is new**. If the name leads to an object when the log reaches it, that
object's list stays, and the delta's is dropped. A Create that was judged as new content
of a file brings **what is inherited only**. So if the log meets no object there, the object
is made anew with that: its author had no right to make it and gets none by it. The log cannot refuse it: it may have been acknowledged.
If the log meets another file there, that file's list stays, as in every case. A change
of rights is its own
entry of the log, for one file, by name and file as a rename is, and holds only
while the name leads to that file **and the file still has the list that the change was
made from**. The row says which entry of the log set its list, and the change says which one it
replaces. Otherwise two people who change a list at the same time could undo each other, and
somebody whose rights were taken away would have them back for good. The one who is late is
told so and tries again. Every replica decides alike, since the hydrator has both.

**Owner and mode.** The owner is the first identity that the list's creator's entry
names. The mode is computed: owner bits from what the owner may do, group bits from
the entry of the first group, others from `every` and `anyone`. For a file, `r` is `read`
and `w` is `write`; for a directory `r` is `list`, `w` is `add` and `x` is `pass`. `x` of a
file is kept and decides nothing: a server cannot tell running from reading. `delete` and
`rights` are not in a mode. **Setting a mode writes `every` for the others and never makes
an entry for `anyone`**, so that `chmod 644` does not open a file to requests without an
identity; it removes one that gives more than the mode shows. A mode that gives the others
more than the group writes an entry for the group that denies. Setting a mode rewrites
these three and narrows every other allow entry to what the new mode shows, so nobody keeps a right that `ls` hides (`I-Acc7`). One exception, as in the
usual NFS servers: a mode without `w` for the owner does not take `write` from them,
because programs make a file read-only and then write it through the handle they
have. It gives them nothing: they have `rights` and could take it. An `open` for
writing is refused by the mode all the same. `chown` needs `rights` and replaces the
creator's entry. The audit log says who did it, so that a file cannot be made to
look like the work of somebody who did not write it.

*Settled in step 7* (`crates/kiseki-common/src/rights/view.rs`):

- *The owner* is the first identity that the list lets change it. *The group* is the first of
  which the list says first that it may do something here. One that is denied something before
  that, or only that, is not the group, and does not become it by `chgrp`: a `chmod` would take the
  denial away. What the list denies the group itself after it has allowed it something is part of
  the mode, which says it anew, and `chgrp` hands it on to the new one. **So whoever wants to keep a
  group out whatever the mode, denies it before anything allows it something.** If there is none, the bits in the middle show what others
  have, and a mode's do nothing: `chgrp` comes first, as `cp -p` and `rsync` do it. A group without
  any right is kept in the list by an entry that allows it nothing.
- *For a directory* the right `read` goes with `r` and `write` with `w`: whoever loses the bit
  loses them, and nobody gets them by it. The owner keeps both.
- **A mode takes `rights` from everybody but the owner**, who could open the thing again. **It
  leaves `delete`**, although `ls` does not show it either: in POSIX that is a right to
  the directory, no mode of a file tells it, and a team that may clean up its directory must
  not lose that by every `tar x`.
- An entry for somebody else keeps of `r`, `w` and `x` what the group or the others have by the
  new mode. It is narrowed, and goes when nothing is left. An entry that denies them stays. What
  the mode gives the group comes after the last such entry, as they may be in the group. So
  somebody who could read by an entry for everybody that stands before the one that denies it to
  them, cannot after a `chmod` to the mode that was there.
- *`chgrp`* leaves the mode as it is. The new group gets what the old one had, or what everybody
  has, and that too comes after every entry that denies somebody else something. What the
  directory hands on stays with the old group.
- What a directory hands on to things made below it does not change by its mode. An entry
  that is narrowed for the directory itself is there twice then. A list has room for 64, so a
  directory whose list hands on to more than about 30 people or groups what the mode takes from them
  here can be refused a `chmod` ("no space left").
- *`x` of a file* is the right `pass` in its list, which nobody asks for. A file inherits
  no `pass`, `list` or `add`, or everything in a shared directory would look like a program.
- **A mode in a request that makes something** (`open`, `mkdir`) is a request to be private if it
  gives the group and the others nothing: then it has only its maker, and who may delete it. If it
  gives only the others nothing (`0640`, as `tar` makes files, or a umask of 027), `every` and `anyone`
  lose what `r`, `w` and `x` show, and whom the list names keeps what is inherited.
  Any other leaves what is inherited, as a default ACL does in POSIX: every program says `0644`,
  so it tells nothing of what is wanted, and must not open the file to the tenant. It does
  nothing where there is no maker to have it alone: without an identity, for the tenant's
  admin, and at a server of one node.
- `chown` gives the new owner what the old one had, below a directory too. An entry
  that denies the new one something stays: it also counts for requests without an identity.
  If it denies them `rights`, `chown` is refused, as the thing would be nobody's. (An entry for a
  group that they are in is not seen: nobody knows here who is in it.)
- *What has no owner* gets one by the first mode that is set: whoever may change its rights and
  has an identity. The tenant's admin does not become it, as that would let them read (`I-Acc10`).
  Without somebody to become the owner a mode is refused, except the one that is there: it
  would shut everybody out. The three bits above `0777` are not kept.
- *A server of one node* keeps no lists, and the list of a bucket itself is changed by its
  tenant's admin (`kiseki-admin rights set`). There, setting the mode that is shown succeeds, and
  any other change is "not supported".
- *Two changes of one file at the same time.* A mode, an owner and a group are worked out again from
  the list that is there by then. A whole list is refused, and its maker looks again. A change
  that changes nothing makes no record and no entry of the log.
- *A request that is sent again*, since its answer was lost, is told what it did: the id of a
  change begins with a tag of the request, of who sent it and of what it asks for. So
  somebody who has given a file away does not hear "permission denied" for having done so. They
  hear nothing else of it: not its size, nor that it was written to. When
  somebody else has changed the list since, the tag is gone and the request is judged as a new one:
  within the 30 s in which a client asks again, a mode, an owner or a group can so take the place of
  a newer one. A whole list cannot, as it names the one it replaces.
- *An outcome is on record for every change that was asked for*, also if its client went away. "Not
  done" is recorded only for answers that say so, and "not confirmed" for all others.
- *Numbers.* The native API says of a file whether the requester owns it and is in its group, and
  names nobody. A mount shows its own files as the local user's who mounted it, other people's as
  `65534`, and `0` where nobody is named. *Each group has a number of its own*, from 2^30 up, made
  with the tenant's name key, so that the number alone tells nobody what the group is called. Who
  guesses the name can check it, by giving a file of their own that group and comparing: inside a tenant
  the name of a group is no secret to somebody who knows it. If all had the same
  one, `cp -p` would take two groups for one and its `chmod` would let the wrong one in. Two groups
  could still have the same number, for one pair in 2^30. Where no group is named, the group of
  the local user is shown, and a program that copies a file has nothing to change.
  A number means something on one machine only, so `chown` by number succeeds for what is
  shown already and is `EPERM` otherwise, as for any user who is not root. To `65534` it is always
  `EPERM`, as that is many people. By name it is `kiseki-client rights owner` and `group`.
- *What programs make of it* was tried on a mount (2026-12-27: coreutils, rsync 3.5.2, GNU tar,
  sed, vim, git). **Times cannot be set** (`utimes` is "not supported"; owed), and several give up
  there before they set the mode. `cp -p`, `rsync -a` and `mv` leave a file with its owner's bits
  only, and say so. `tar -xp` keeps the files and ends with an error. `rsync -rlp`,
  `cp -r --preserve=mode`, `tar -xpm`, `install`, `sed -i`, vim and git work. A copy of a `0640` file
  has `0600`, as its group is not known here. `tar` is why a creation mode of `0640` counts: it sets no
  mode afterwards that it has asked for already, and left such files open to the whole tenant.
- *Over NFS* (step 7c) SETATTR sets the mode by the same rules, and NFSv4 the owner, the group and
  the ACL too. **What cannot be set is refused** and never acknowledged: whoever closes a file must
  not believe that it is closed. So until steps 8 and 9, when a request over NFS has an identity,
  a `chmod` is `EPERM` except to the mode that is shown, and programs that set modes, as
  `cp -p`, `install -m` and `tar -p`, say so. (Before, a `chmod` over NFS answered that it had
  worked, and changed nothing.)
- *An exclusive create* (`O_EXCL`) has no room for a mode in NFSv3. Linux sends it right after, in a
  SETATTR with both times, which a `chmod` never has; if that is refused, `open` fails and an
  empty file is left behind. So the first SETATTR of a mode and both times that the maker sends within
  60 s is the mode that the file is made with, by the rule for those above. The same request
  (its RPC number) sent once more is done already; any other is a `chmod`, of the same mode too. Without
  an identity the answer is OK and nothing is private, or nobody could open a new file. A
  node remembers this in its memory; at another one the mode is a `chmod`, which for a `0644` opens the
  file to the tenant's identities, and is refused to a request without one. NFSv4.1 can bring
  the mode with the create, and the server says so (`suppattr_exclcreat`): without
  that Linux leaves the mode out and tells nobody.
- *Owner and group* are `NAME@ISSUER` in NFSv4, with `%40` for an `@` in the name. Whoever may not see
  the rights list is told `nobody@kiseki.local`, and `root@kiseki.local` stands where the list names
  nobody. To set what is shown is always done, and needs no right. A number, which Linux sends
  without Kerberos, is `BADOWNER`: Linux then sends names for as long as the mount lasts,
  `user@DOMAIN` as its `idmapd.conf` has them, and `chown` says "invalid argument" unless that is the
  `NAME@ISSUER` here. `0` where nobody is named is what is shown, and `root@kiseki.local` too. NFSv3 has numbers only, as a mount has: the group's own and `65534` for an
  owner; setting them is `EPERM` unless they are the ones shown, and always for `65534`. What
  a client says of them when it makes something is ignored in NFSv3, as some send it always, and
  the answer shows whose it is; NFSv4 refuses it.
- *The ACL of NFSv4* (attribute 12) is the rights list. Both are read from the top, and the first entry
  that names who asks and what they ask for decides. Each right has bits of its own: `read`
  is `READ_DATA`, `write` both `WRITE_DATA` and `APPEND_DATA`, `pass` `EXECUTE`, `delete` `DELETE`, `rights`
  both `WRITE_ACL` and `WRITE_OWNER`. Of a directory `list` is `LIST_DIRECTORY` and `add` both `ADD_FILE`
  and `ADD_SUBDIRECTORY`; its own `read` and `write`, for which NFSv4 has nothing, are the bits for named
  attributes, which do not exist here. An entry that is for files and for directories is two there.
  `EVERYONE@` is `anyone`, also without an identity, and `AUTHENTICATED@` is `every`. `OWNER@` and
  `GROUP@` are taken for whom they are at that moment, and refused in what a directory
  hands on, where they would be other people.
- *An ACL that cannot be kept exactly* is refused: an entry with half of a right, whether it allows or
  denies, and one that denies to see the attributes. Of one that allows, what there is no right for at
  all is left out. An ACL that is empty, or of which nothing is left, is refused: one client means by it
  that there is none, and a list that says nothing shuts everybody out. An entry for a group that
  gives it nothing is kept only for the group that the file has already, since it says no more than
  that. Two people who set an ACL at the same time: the later one counts, as
  the protocol has no way to say which list it replaces.
- *`kiseki-client rights`* works at a node without a mount. `apply` gives all that is below a directory
  what its owner would get if they made it there now, one change per object. It names what it may
  not change and goes on. It can open what somebody closed on purpose, and says so. It
  also reaches an object that came over S3 and has directories in its name that nobody made,
  which no directory shows: that one goes by the nearest directory above it.

### D6. What each operation needs

"Dir" is the nearest directory above the name, by the rule of D5. `pass` on the
namespace and on every directory above is always asked, too. The last column is **the
name that a policy (D9) is asked on**; `a/` is a directory's name, with the slash, and
the empty name is the namespace's root. The root is not above itself: what is asked of
the namespace as a directory (its names, its attributes, its list) needs the right in the row
and no `pass` besides (`I-Acc4`: "every directory above the object"). A policy knows only names, not which of them are
directories, so for it the directory of `secret/k` is `secret/`, whether anybody made one
or not.

| Operation | S3 | POSIX, native | Needs | Policy is asked |
|---|---|---|---|---|
| read content | GET | READ, SEEK, READLINK, GetObject, ReadSealed and ReadSealedKeys (with the keys of what is read, ADR-042 §10.1, ADR-056), ReadVersion, a layout for reading | `read` on the object | `read` on its name |
| attributes | HEAD | GETATTR, LOOKUP, SECINFO, ACCESS, HeadObject, LookupByName, PathLookup | `read` on the object, or `list` on its dir; **of a directory, the root included, also `pass` on it** | the same right, on the name or the dir; for `pass` nothing |
| names | ListObjects, ListUploads | READDIR, ListObjects | `list` on each dir whose names are shown, **and `pass` on it if sizes and times are shown too**, as over S3 and in the native ListObjects; what is in a dir that does not let the requester is left out **before the page is made up**, so that neither its size nor the mark for the next page tells of it | `list` on the name of **every** directory between what is listed and the name shown, by the names alone; for a common prefix, on that prefix, which is shown only if something below it is |
| new object | PUT, start and complete an upload | CREATE, OPEN with create, SYMLINK, PutObject | `add` on dir | `add` on the new name |
| new directory | | MKDIR | `add` on dir; `rights` too, if something is below the name | the same, on the new name with a slash |
| new content | PUT, start and complete an upload | WRITE, truncate, ALLOCATE, a write lease, a layout for writing | `write` on the object | `write` on its name |
| remove | DELETE, DeleteObjects (each) | REMOVE, RMDIR, DeleteObject | `delete` on the object | `delete` on its name |
| rename | | RENAME | `delete` on the source; `add` on the new dir; `delete` on what is replaced; `rights` on the new dir if a directory gets something below it | `delete` **and `read`** on the old name; `add` on the new; `delete` on what is replaced |
| times, size as in truncate | | SETATTR | `write` | `write` on the name |
| read the list | GetObjectAcl | ACL attribute, native verb | `read` on the object, or `rights` | the same right, on the name |
| change the list, mode, owner | | SETATTR, native verb | `rights` on the object | `rights` on the name |
| upload a part, list parts | UploadPart, ListParts | PutPart | what completing it needs, and that the requester started it; of an unidentified one any other unidentified request may go on | as completing it |
| abort an upload | Abort | AbortMultipart | that the requester started it, and nothing else: it takes away only what they sent | for somebody else there is no such upload |
| lock | | LOCK, LOCKT | `read` for a shared lock, `write` for an exclusive one | the same right, on the name |
| renew or give back a lease, a lock or a layout | | RenewFileLease, ReleaseFileLease, LOCKU, FREE_STATEID, OPEN_DOWNGRADE, LAYOUTRETURN, LAYOUTCOMMIT | that the requester holds it (a layout given back is only forgotten here, so nothing is asked); to renew it, also what getting it needs | as getting it |
| a change made under a lease | | UnderLease | what the verb in it needs, and that each lease it names is that of its file: id and token, whoever asks (ADR-042 §9.1) | as that verb |
| store what is held back of a file | | COMMIT, Fsync, CLOSE | for what the requester wrote nothing: it was judged as a write, and is again when it is stored; else what `attributes` needs, or `write` | the same right, on the name |
| the namespace's list and policy | Get/Put/DeleteBucketPolicy | native verb, `kiseki-admin` | `rights` on the namespace | `rights` on the root |
| make a namespace | CreateBucket | | the tenant's list of who may, D8 | none is there yet |
| remove a namespace | DeleteBucket | | `delete` on the namespace; then 501, see below | `delete` on the root |
| see that a namespace exists | HeadBucket, ListBuckets, GetBucketLocation | | an identity, or any entry for `anyone` in its list; else refused, and not listed: that it exists is no secret inside its tenant (`I-Acc5`) | nothing |
| a read pin (ADR-060) | | MakeReadPin, ReleaseReadPin | as to see that the namespace exists; to release one also its id. What is read by a pin has the rows above, and is judged by the namespace's list and policy of now and the other lists as the pin has them (ADR-060 D6) | nothing |
| whether the tenant's key is there, which nodes there are and which lead its shards | | GetTenantKeyState, GetTopology | a credential of the tenant: no namespace is named | nothing |
| what a client may keep (ADR-031 §12) | | GetCachePolicy | a credential of the tenant. It names a namespace, and one that is not there or is another tenant's is answered as one where nothing may be kept. It touches no data, so it leaves no record and counts against no limit, as `GetTenantKeyState` | nothing |
| where the root is, what the server can do, which data servers there are | | mount, PUTROOTFH, FSSTAT, FSINFO, PATHCONF, GETDEVICEINFO | a credential of the tenant: the answers are the same for every namespace and tell of no file | nothing |
| a pass for NFS | | GetNfsPass | a token that holds, beside a certificate of the tenant that is not an admin's: the pass is for whom the token names, and names no file | nothing |
| workflows and hints | | the advisory calls | a credential of the tenant, as today: they are told of no object's name, and `I-WA3` answers for them | nothing |

The names that the code has for them. COPY, LINK and MKNOD are refused for everybody.

| Row | GatewayOps | S3 | native | NFSv4 | NFSv3 |
|---|---|---|---|---|---|
| read content | `read` `read_pinned` `read_sealed` | `get_object` | `GetObject` `ReadSealed` `ReadSealedKeys` `GetObjectStream` `GetObjectByPin` `Readlink` `Read` `ReadVersion` | `READ` `READ_PLUS` `READLINK` `SEEK` `LAYOUTGET` | `READ` `READLINK` |
| attributes | `attributes` `attributes_pinned` `current_name` `lookup_object_by_name` `file_now` `file_rights` | `head_object` | `HeadObject` `HeadObjectByPin` `LookupByName` `PathLookup` `Getattr` `Access` | `GETATTR` `LOOKUP` `SECINFO` `ACCESS` | `GETATTR` `LOOKUP` `ACCESS` |
| names | `list` `list_named` `list_pinned` `list_files` `list_directory` | `list_objects` | `ListObjects` `ListObjectsByPin` `ReadDir` | `READDIR` | `READDIR` `READDIRPLUS` |
| new object | `write` `write_with_forwarding` `create_node` `start_multipart` `complete_parts` `complete_multipart` | `put_or_upload_part` `post_multipart` | `PutObject` `PutObjectStream` `InitMultipart` `CompleteMultipart` `Create` `Symlink` | `OPEN` `CREATE` | `CREATE` `SYMLINK` |
| new directory | `create_node` | | `Mkdir` | `CREATE` | `MKDIR` |
| new content | `write` `write_with_forwarding` `start_multipart` `complete_parts` `complete_multipart` | `put_or_upload_part` `post_multipart` | `PutObject` `PutObjectStream` `InitMultipart` `CompleteMultipart` `Write` `AcquireLease` | `WRITE` `ALLOCATE` `DEALLOCATE` `LAYOUTGET` | `WRITE` |
| read the list | `file_list` | | `GetFileRights` | `GETATTR` | |
| change the list, mode, owner | `change_file_rights` | | `SetFileRights` `Setattr` | `SETATTR` | `SETATTR` |
| store what is held back of a file | | | `Fsync` | `COMMIT` `CLOSE` | `COMMIT` |
| remove | `delete` `delete_by_name` `change_name` | `delete_or_abort` | `DeleteObject` `Unlink` `Rmdir` | `REMOVE` | `REMOVE` `RMDIR` |
| rename | `change_name` | | `RenameWithinShard` | `RENAME` | `RENAME` |
| times, size as in truncate | `write` | | `Setattr` | `SETATTR` | `SETATTR` |
| upload a part, list parts | `upload_part` | `put_or_upload_part` | `PutPart` | | |
| abort an upload | `abort_multipart` | `delete_or_abort` | `AbortMultipart` | | |
| lock | | | | `LOCK` `LOCKT` | |
| renew or give back a lease, a lock or a layout | `change_lease` | | `RenewFileLease` `ReleaseFileLease` `RenewLease` `ReleaseLease` | `LOCKU` `FREE_STATEID` `OPEN_DOWNGRADE` `LAYOUTRETURN` | |
| a change made under a lease | `judge_leases` | | `UnderLease` | | |
| make a namespace | `make_namespace` | `create_bucket` | | | |
| remove a namespace | `remove_namespace` | `delete_bucket` | | | |
| the namespace's list and policy | `namespace_policy` `change_namespace_policy` | `list_objects` `create_bucket` `delete_bucket` | | | |
| see that a namespace exists | `see_namespace` `namespace_names` `posix_namespace` `object_namespace` | `head_bucket` `list_buckets` | | | |
| a read pin (ADR-060) | `make_pin` `release_pin` | | `MakeReadPin` `ReleaseReadPin` | | |
| whether the tenant's key is there, which nodes there are and which lead its shards | `tenant_key_state` | | `GetTenantKeyState` `GetTopology` | | |
| what a client may keep (ADR-031 §12) | `cache_owner` | | `GetCachePolicy` | | |
| where the root is, what the server can do, which data servers there are | | | | `PUTROOTFH` `GETDEVICEINFO` | `PATHCONF` `FSSTAT` `FSINFO` |
| a pass for NFS | | | `GetNfsPass` | | |
| says nothing of anybody's data | `fsync_pending` `outcome` `write_memory` `room_for_file` `take_edit` `posix_read_floor` `presented_read_floor` `perspective_now` `observe_perspective` `names_readable` `identity` | | | `EXCHANGE_ID` `TEST_STATEID` `CREATE_SESSION` `DESTROY_SESSION` `SEQUENCE` `BIND_CONN_TO_SESSION` `SECINFO_NO_NAME` `DESTROY_CLIENTID` `RECLAIM_COMPLETE` `PUTFH` `GETFH` `SAVEFH` `RESTOREFH` `IO_ADVISE` `LAYOUTERROR` `COPY` `LINK` | `NULL` `MKNOD` `LINK` |

- **A namespace is made with its first list and its name in one command**, so there is
  no moment at which it is anybody else's. Of two that ask for one name, one makes it,
  and the other is told that it is taken, also if both are of one tenant: it would
  otherwise take the first one's list for its own. The list is
  written also if it is empty, because the maker has no identity and the settings give a
  new namespace nothing. It is then shut until the tenant's admin sets a list. Without
  a list it would be open to everybody under `dev` (D8), and `nobody` the weakest setting.
  What an operator makes for a tenant gets the same list, without a maker's entry. It is
  not made while the settings cannot be read.
- **ListBuckets has what a requester made.** The control plane keeps the name, sealed
  under the tenant's key (`I-L7`, `I-Acc8`). A namespace's id is a hash of its name, so
  one from before, or one that an operator made, is not in ListBuckets; HeadBucket finds
  it. One whose record cannot be read is left out of the listing, and logged. A server of one node keeps no names past a restart.
- **DeleteBucket is not built.** Every shard would have to agree that the namespace is
  empty and to take no write from then on. Whoever has the right is told 501.
- **The table is checked.** `verification/requester-table.py` takes the operations from `GatewayOps`, the native
  service's definition and the list of NFS procedures, and fails on one that has no row
  here. LINK is not supported and stays so. Copying is answered 501 today; when it is
  built it needs `read` on the source and what a PUT needs.
- **Why a rename asks a policy for `read` on the old name.** "Nobody reads `secret/*`"
  would otherwise be passed by renaming a file out of `secret/`. Lists do not need it:
  the file's list moves with it, or is written down by the rename (D5).
- **Why `pass` shows a directory's attributes.** A client that may read `d/x` has to look
  up the root and `d` first. If those were hidden, what S3 permits could not be reached
  over NFS or FUSE. What is shown of a directory to somebody who may only pass is that it
  is there, its owner, mode and times, and not its entries.
- **Why a listing over S3 asks for `pass` too.** It tells of each object what HEAD does,
  and HEAD asks for `pass` on every directory above. READDIR tells names only.
  A namespace that lets somebody `list` but not `pass` refuses them the listing over S3,
  and what is in such a directory further down is left out.
- **What the server looks up for itself.** `file_now` is told what its answer tells the
  client: attributes, content (where a symlink leads, that a file is empty, which object a
  layout is for), or nothing. "Nothing" and `list_files` are the server's own look on the
  way to something that is judged by itself, and what they find is not shown. The answer
  to a change shows the attributes of what was changed to whoever changed it, also if they
  have just given it away; what this node cannot work out then is left at a constant
  instead of failing a change that was made. Over NFSv4
  a client asks for them with a GETATTR in the COMPOUND that makes the thing, which
  counts as that answer.
- **A name in a directory that the client has a handle of.** The directory is asked about
  first, as GETATTR does, before anything is said of the name. Otherwise "no such name",
  or "not a name", would tell that a hidden directory is still there.
- **ACCESS** says which rights the requester has: of a file READ and EXECUTE for `read`,
  MODIFY and EXTEND for `write`, DELETE for `delete`; of a directory READ for `list`, and
  LOOKUP and EXECUTE for `pass`. MODIFY, EXTEND and DELETE of a directory come together,
  to whoever has `add` on it or `delete` on what inherits from it, since Linux asks for all
  three before it removes a name. It is a hint for the client: each operation is judged
  all the same, and by the policy, which speaks of names that ACCESS does not know. A file
  whose own list alone lets somebody remove it does not show in the
  bits of its directory, and Linux then does not send the removal.
- **An OPEN of a file that is there** asks what LOOKUP asks. Whether it may be read or
  written is asked by each READ and WRITE, and ACCESS tells the client beforehand.
  The native API has an `Access` of its own, and a mount asks it when a program opens a
  file, for reading, for writing or for both. The kernel has pages from earlier reads that
  it shows without asking the server, and it tells of a refused read as an I/O error; what
  a program writes is sent later, so it would learn of a refusal only from `close`. An
  open with `O_CREAT`
  makes the file only if nothing has the name, and else opens it as any other; if the
  user may not know that it is there, it is refused. *Limit:* what is open, or
  mapped, goes on showing the pages that the kernel has of it.
- **A change is judged before anything is said of what is there**: that the name is
  taken, that it is a directory or none, that something is in it. Whoever may not make a
  thing of that name is refused, taken or not. Whoever may see what has the name is told
  that it is there, whether or not they may make one: a program that opens a file with
  `O_CREAT` then opens it as any other.
- **COMMIT and Fsync store what others and the one who asks have sent**, each part judged
  as its sender's. For what the requester sent they ask nothing more. For what somebody
  else sent the requester has to be somebody who may know of the file or write to it,
  since the answer tells whether it could be stored; whoever may not is refused as GETATTR
  refuses them,
  whether anything was held back or not. A program may call `fsync` on a file that it has
  open for reading. CLOSE closes the file for everybody, and leaves what others sent.
- **What is held back is stored after the decision, not before it**, by a read, a GETATTR
  and a layout too: how long that takes, and that it does not work now, tells of the file.
- **To open a file by its handle asks what LOOKUP asks**, as to open it by its name does.
- **SETATTR of the mode, the owner, the group or the ACL** asks for `rights`, as D5 has it, and
  over NFS for nothing if it is what is shown already. In one request the size comes first, which
  needs `write`, then the ACL, the group and the mode, and the owner last: each can take from who asks
  what the one before needed. If there are a mode and an ACL, the ACL counts: the mode is to be set
  before it (RFC 8881 §6.4.1.3), and an ACL replaces all of it. An attribute that the server does not know refuses the whole request.
- **A removal by id** is judged by the name that leads to the object now. An object without
  a name is not there for anybody but the tenant's admin (`kiseki-admin unnamed`).
- **A list that leaves no room** for the entry of whoever makes something below it is
  refused when the directory is made (`NOSPC` over NFS), not when somebody makes that thing.
- **A namespace of another tenant is answered as one that is not there** (`I-T1`): a
  listing of either is `NoSuchBucket` over S3.
- An upload gets the name that it is for, and the requester, both sealed. An
  S3 upload has a name when it starts; the native API gets one, and an upload without
  a name is refused. A lease names a file by
  its id and is kept in the memory of the node that gave it. Leases are for writing only.
  Who holds one is told to nobody.
- `x-amz-acl` and `PutObjectAcl` answer as AWS does for a bucket with ACLs switched
  off: `AccessControlListNotSupported`, `bucket-owner-full-control` accepted.
- **Judged for each operation**, open files, handles, layouts and leases included.
  The server keeps no "was allowed" for a client. A data server judges each READ by
  the requester of its own connection; the handle's MAC says what it is for, not
  who may.
- **Bytes that the server holds back** (NFS WRITE until COMMIT). There is one image for
  each file, as today, and it says which ranges came from whom. A WRITE is judged when it
  arrives, after the POSIX floor, and again when it is stored, as a write of the one who
  sent it, whoever caused the flush. For the second judgement the identity counts as it
  was at the WRITE: a token that expired in between ended no right. Ranges of somebody
  who may not write any more are left out, the others are stored. **A WRITE that touches a
  range of another requester's that is not stored yet has that one stored first**, so what
  is left out never lies over somebody else's bytes. When something is left out, the
  file's write verifier changes, so every client's COMMIT tells it to send again what it
  has not seen committed, and the one who lost the right is then refused at the WRITE. The old content that a partial write is laid over is
  read by the server for that, is part of `write`, and is shown to nobody by it. Whoever
  may read the file sees what is not stored yet, as today.
- **The same request again.** A server that has made a change and is asked for the same
  once more (a retried REMOVE, RENAME, exclusive CREATE, or completion) looks for that
  first and answers as it did then. Otherwise a second DELETE would be refused, since what
  is gone gives nobody a right. The memory of what was done is kept per requester, not
  per tenant.
- An upload is judged when it starts and again when it is completed. A part
  is judged by what the node has at hand; if that says no, the barrier is asked, and only
  its no is an answer. A completion that is sent again is judged again. If it is judged by
  something else than the try before it, that try is given up first, since what it says of
  rights was sealed with it. **An upload is its starter's**: the same issuer and subject,
  whatever groups the token names by then, or both without an identity. To everybody else
  there is no such upload.
- **A PUT under a condition.** "Only if nothing has the name" can only make something, so it
  asks for `add`, whatever is there, and whoever may `add` learns that the name is taken.
  Any other condition asks as a plain PUT does. The answer to a refused PUT is always 403.

**A refusal** (`I-Acc5`) is told to whoever may know that the thing is there: who may
`read` it, `list` the dir of what refused, or `pass` it if it is a directory. S3: 403 `AccessDenied`; POSIX: `EACCES`.
Everybody else gets exactly the answer for a name that is not there: GET and HEAD 404,
DELETE 204, POSIX `ENOENT`, and for a PUT 403, which is also the answer where the
requester may not `add`. So nobody is told that a thing is gone and can go on reading it.
Whoever may `add` to a dir and neither `list` it nor `read` the object can still learn
that a name is taken, because the write is refused. That is so in every system with such
directories; who cares gives each writer a directory. The refusal is decided after the
same lookups and waits as the answer for a missing name. One difference stays: a row can name a
position that this node has not applied (D7), and if it does not get there in time the answer is
503, where a missing name is 404. It says that the node is behind, to somebody who asks for that
name just then.

### D7. Which state a request is judged by

**A read** is judged by the row that it is answered from: the name, the row, its
list and the rows of the directories above are taken from the store in one snapshot,
then content is fetched for that row. If the name is looked up again, it is judged
again. How recent the snapshot is, the floors say that exist: I-V3 for POSIX,
`I-CS2` for S3.

A file and a directory above it can be in two shards, and a node can have applied more of
one than of the other, under either floor. People rely on order in both directions: they
close a directory and then write into it, or clean a file and then open its directory. So
**the snapshot has to have everything that the writers of its rows had seen**:

- Each delta carries **the positions that its own request was judged by** (the rights
  barrier's answers, below) for other shards than its own. For a file those are the shards
  of the directories above, usually none. For a directory, made or given a new list, they are
  all shards of the namespace, since what is below can be in any of them; that change meets
  I-V3's barrier. The namespace's own list and policy carry them, too.
- The row keeps the **highest** position for each shard, not those of its last delta, which can
  have been judged earlier than the one before it.
- A reader takes one snapshot of the name, the row, its list and everything above. If one
  of these names a position that the node has not applied, it waits for that shard, as long
  as the floors allow, and takes **the whole snapshot anew**. When nothing is missing it
  judges and answers from it. If that takes longer than the floors allow, the answer is 503.
- *After a split or a merge* a row can name a shard that is gone. The base of a shard that
  was cut from it, and the join in the one that took it over, say from which shard and up to
  which position. Having applied that is enough. And a node that has the rows of a new shard
  has to have applied **the old one up to the cut**: those rows were next to the others of the old
  shard when they were written, and name no position in it. The store knows it
  (`base_from`): a shard of the namespace that is behind that counts as missing, whatever the
  rows say. For the same reason a node that has a shard's log from after the cut has to
  have the new shard as well, up to where that one took the rows over: a base from after
  the cut comes without them. If the node does not know the shard, or
  what became of it, its map is old: it confirms the control plane first.
- *A restore* clears the positions in the rows that it makes, and those that removed
  directories left, since they are of other logs. (Not built: a restore makes no rows yet.)

This uses no clock. A read waits longer only when the node is behind on something that a
writer had already seen.

**A change** must see every change of rights that was acknowledged before it began
(`I-Acc3`). Those are of two kinds:
1. New lists and removals are acknowledged once they are in the log. A tip
   confirmed by the leader covers them.
2. New objects are acknowledged over S3 before they are in the log (ADR-047). If a
   PUT did not see one of these, it would be judged as making a new object, by `add`,
   and overwrite somebody else's.

So a **rights barrier** is asked of the leader of each shard that has the name or one of
the names above it: *the position that has every change of rights to these keys that was
acknowledged before now.*

- The leader asks the voters what they hold about the given `hashed_key`s that is not in the log yet,
  and goes on as soon as enough of them have answered: as many as I-V3's barrier needs, so that at least
  one of them has any given acknowledged write. Usually none has anything, and the leader confirms that it
  still leads. Otherwise it makes a round as I-V3's barrier does and waits for what is pending with one of the
  keys. (A full round each time would carry every voter's whole backlog, and would wait 200 ms for a
  voter that is down.)
- **The position is that of the last entry that can be about the names**, and not the log's tip.
  With the tip a write waits for everybody's writes, and measured, that doubled what a small PUT
  takes. A creation that was acknowledged before it was in the log is about the name of its key only.
  Every other entry counts for all names, since what is said about a renamed file goes by another key;
  so does all that a leader has from a snapshot. The leader looks after it has confirmed its tip.
- **A leader refuses a key that its shard does not have now.** The asker then confirms the
  control plane, routes anew and asks again. A node that has not heard of a split or a
  merge would otherwise be told, truthfully and uselessly, that the old shard has nothing.
- **The keys** are those of the names, whether anything is there or not. What is said about a renamed
  object goes by the key of the name that it was made with (ADR-047), but in the same shard (ADR-033
  §3a), so the position covers it. A write that is acknowledged before it is in the log goes by the
  name that it was sent to.
- **A name** has at most 4096 bytes, directories included. Each `/` is one more key to ask for, so
  without a limit one request could cost as much as thousands.
- The asking node waits until it has applied those positions, takes the snapshot and
  judges.

**When it is judged.** The judgement that counts is taken **after the body has arrived**
and before the change is recorded as an intent or in the log. The barrier starts when the
last part of the body is there and runs beside sealing and storing the chunks, whose
references are given up if the answer is no, as a write that failed for another reason
does today. So what a right that is withdrawn while a long
upload runs still permits is one barrier long. In addition, the request's headers are
judged by what the node has at hand, to spare a hopeless body: if that says no, the
barrier is asked, and only its no is an answer. (That about the headers is not built:
today a refused body is received first.)

A node that cannot meet the barrier in time answers a PUT with 503, as it does a read. It
took one before that, behind its log or not.

- POSIX changes and deletes meet I-V3's barrier already, which covers more. An NFS WRITE
  that is held back does not, so it is given the floor when it arrives (D6).
- A change over POSIX is judged once, by one look after that barrier, and each delta says
  where the look had the other shards (`judged_by`). For a new version of a file they are
  read anew. The removal of a file carries none, since what is gone is shown to nobody.
- **The removal of a directory carries those of all shards**, and so does its rename. It
  shut people out of what was below it, and what was removed from it before can still be
  there on a node that has not applied that shard. Its row is gone, so the store keeps the
  highest position for each shard with the shard of the directory, and a look that asks
  for that shard counts them. So do the positions in the row that goes. A look asks each
  shard that was split off from one it was told of, too: the node can have applied a cut
  before it hears of the new shard. The positions go along with a shard's base, and to the shard that
  takes rows over in a split or a merge.
- New objects are acknowledged early over S3 and by the native API's object calls.
- Whether the object is new, by which it was judged, is not trusted by the log: the
  rules of D5 hold either way.
- New content counts as a change here, too. An overwrite makes the object anew if it was
  removed (D5), so a later request has to see it.
- **Cost:** one round to the leader of each shard that has the name or a name above it, at
  the same time; in a namespace of one shard, that is one. To be measured before the step
  that switches it on is merged: three nodes, small PUTs, one shard and four, a name at
  depth 1 and 5, median and p99. The numbers go into this ADR. If the median grows by
  more than a quarter, the barrier starts with the headers for bodies that are complete
  by then.

**Measured** (2026-12-26): three nodes on one machine, release build, S3 PUTs of 4 KiB
for 6 s, the barrier in front of the write and not beside its sealing. Each number is the
median of three runs, in milliseconds.

| Case | median without | median with | p99 without | p99 with |
|---|---|---|---|---|
| 8 writers, 1 shard, depth 1 | 3.2 | 3.8 (+19 %) | 28 | 34 |
| 8 writers, 1 shard, depth 5 | 3.2 | 4.0 (+23 %) | 70 | 36 |
| 8 writers, 4 shards, depth 1 | 3.2 | 4.1 (+27 %) | 31 | 36 |
| 8 writers, 4 shards, depth 5 | 3.2 | 4.0 (+23 %) | 31 | 36 |
| 8 writers, 1 shard, a voter down | 3.0 | 3.8 (+24 %) | 27 | 31 |
| 64 writers, 1 shard | 5.7 | 20.7 (3.7 times) | 180 | 110 |

- Writes per second fall by 19 to 33 %.
- One case with 8 writers is over the quarter, so the barrier was to start with the
  headers for bodies that are complete by then. See below for what became of that.
- Half of the rounds take 0.5 ms. About one in twenty waits 10 to 15 ms for a disk: the
  loop of a shard's Raft group does nothing else while it stores entries. With 64 writers
  most of them meet such a round. Two ways out were tried and brought too little to keep
  them: writers that share a round (15 to 19 ms), and with it a log that tells Raft
  later that its entries are stored (15 ms).
- Three nodes that share one disk stall each other. On hardware of their own it was not
  measured.

**Measured as built** (2026-12-27, slice e4b): the same cases for 4 s, the whole judgement
(barrier, look, list) beside the sealing, against the same program with the judgement
switched off. Median of three runs, in milliseconds.

| Case | median without | median with | p99 without | p99 with | writes per second |
|---|---|---|---|---|---|
| 8 writers, 1 shard, depth 1 | 3.2 | 3.9 (+22 %) | 27 | 35 | -34 % |
| 8 writers, 4 shards, depth 1 | 3.2 | 4.0 (+22 %) | 29 | 35 | -30 % |
| 8 writers, 4 shards, depth 5 | 3.2 | 4.0 (+25 %) | 32 | 34 | -28 % |
| 8 writers, 1 shard, a voter down | 3.1 | 3.9 (+26 %) | 27 | 30 | -37 % |
| 64 writers, 1 shard | 5.9 | 21.4 (3.6 times) | 119 | 82 | -37 % |

- Running beside the sealing gains next to nothing: a small body is sealed much faster than a
  leader answers. **The barrier does not start with the headers** (*architect default*): a
  body of 4 KiB arrives with them, so that would gain as little, and a judgement would
  begin before the body is there.
- What is left is the round to the leader itself. That is the price of `I-Acc3`: a node must
  not judge by what it had a moment ago.
- **With 64 writers it was not the disk, as was written here, but a lock** (2026-12-28). The
  state of a shard was behind a lock that is handed on in order, and stood idle until each
  next task had been woken. It is another lock now, and the tip of a log is read without
  going through it. The last row of the table, measured again with the judgement on: 9.5 ms
  instead of 21.4 (five runs: 8.4, 9.3, 9.5, 11.9, and 31.7 where the disk stood still). With 8
  writers it brings nothing that can be told from the noise (3.9, 4.7 and 6.7 ms).

**The namespace's list and policy** come from the node's copy of the control plane,
confirmed no more than `δ_Z` = 60 s before the request began; for reads, the stricter
of that and what the staleness floor asks for. **A copy that is older is not used**:
503, neither served nor refused (F-Acc3).

**What stores a list asks the control plane first** (2026-12-28). A node may judge by a list
of the namespace that is a minute old, and is right again a minute later. But what that list
hands down is written into a new object, and would stay there: an entry that was taken away
would be handed out for good, and a new denial would be missing. So every request that makes
something has the control plane confirm the node's copy as of now, beside the barrier of the
shards. Requests that wait together share one confirmation. If the control plane does not
answer, nothing is made: 503. `mkdir`, creates over POSIX and conditional PUTs did this already;
an unconditional PUT, the end of a multipart upload and CreateBucket (which copies what the
tenant gives a new namespace) did not.
- An overwrite asks too, although the file keeps its list: if it is gone by the time the log
  comes to the write, the write makes it, and with this list.
- The start of an upload makes nothing, so there a copy that is a minute old will do.
Measured 2026-12-28 (three nodes on one machine, PUTs of 4 KiB over S3, four runs each): no difference that can be
told from the noise. Median 4.0 to 4.6 ms with 8 writers (before: 3.9 to 5.3), 10.3 to 13.4 ms with 64 (before: 11.0 to 20.1).

### D8. Namespaces and defaults

The tenant has two settings that its admin makes: **who may make a namespace** (a
list as in D5 with the right `add`), and the **list that a new namespace gets**
besides its creator's entry.

| | who may make one | a new namespace's list |
|---|---|---|
| default | nobody but the tenant's admin | the creator's entry: all seven rights, for things made below too |
| `KISEKI_PROFILE=dev`, bootstrap tenant, plaintext | `anyone` | `anyone`: everything |

The second row is **worked out, not stored**: a node of a cluster uses it where that tenant
has no settings, the profile is `dev` and there is no TLS, and it says so at each start. Under `production` it does
not exist, whatever the cluster ran with before. As inheriting copies entries into what is
made, a cluster that is turned from `dev` to `production` has objects that are open to
anyone in the tenant. The documentation says so. *No command lists them, and none changes
the list of a file before step 7: do not keep what was stored under `dev`.*

**A cluster without TLS and without `dev`** knows no tenant's admin, so every bucket is
closed and nobody can open one. It says that at each start. The same holds under `dev` for
every tenant but the first.

**A server of one node**, whatever its profile, has no control plane that could keep a provider, a list or settings,
so everybody of a tenant may do everything there but change rights, and it says so at each
start. That is worked out at each request too, and is not inherited into rows. An object with a
list of its own is judged by that list there too. *Until step 5b (2026-12-27)* the same held on
every cluster for a tenant without a provider, since nobody could be identified. NFS clients
are unidentified until steps 8 and 9, and need an entry for `anyone`.

The tenant's admin may make namespaces and has no right to what is in them. An
admin's certificate has `rights` everywhere by office, over lists and policies, and
nothing else, except to name or remove an object without a name (D1, `I-Acc10`). A namespace
that has no list gives nobody anything.

**Access keys of ADR-058 stay.** They are unidentified, so they do nothing until the
tenant's admin gives `anyone` a right. That is the switch; there is no second
one.

### D9. Policies

A policy narrows, belongs to the namespace, is asked on every protocol, and is
refused when it is stored if it cannot be judged everywhere (owner).

- Written as an S3 bucket policy, at most 20 KiB and 100 statements: `Effect`,
  `Principal`, `Action`, `Resource`. **It is asked on the names in D6's last column, for
  each right that is needed.** So `Resource` can be a prefix of keys, and counts for
  objects that do not exist yet. A statement that denies wins; otherwise one has to
  allow; none is no.
- **Listing** is asked for every directory between the one that is listed and the name that
  would be shown, each by its name with the slash and by the names alone (D6). `Resource`
  of the bucket itself means, for `s3:ListBucket`, the root and every directory in it, as in
  AWS; a prefix narrows it. So a statement that denies listing `secret/*` hides `secret/k`
  from a listing of the root as well, over S3 and over READDIR, although nobody ever made
  a directory `secret`.
- `Principal`: `"*"`, which is `anyone`, as in AWS, or `{"Kiseki":
  ["identity/<issuer>#<subject>", "group/<issuer>#<name>", "every"]}`. The first `#` ends
  the issuer, which has none (D2). A principal of AWS is refused, since nobody here is one.
- **A statement that denies applies to every request without an identity**, whomever it
  names (D3). So `Allow *` with `Deny identity/…` cannot be passed by leaving the token
  out. It also means that such a policy shuts out NFS until steps 8 and 9, and long-lived
  access keys. The answer to storing one says so.
- `Action`: `s3:GetObject` is `read`; `s3:PutObject` is `add` and `write`;
  `s3:DeleteObject` is `delete`; `s3:ListBucket` is `list`; `kiseki:ChangeRights` is
  `rights`; `s3:*` and `*` are all. An action of S3 that Kiseki doesn't have is
  refused.
- A renamed file is asked about by its new name from then on. D6 says what the rename
  itself needs.
- `pass` is not asked of a policy: it is about ways, and the policy sees the name.
- `Condition`, `NotPrincipal`, `NotAction`, `NotResource`, and any field that is not
  known are refused with 400 that names it. Conditions on time, address and transport
  could be judged on every protocol; they are left for when somebody needs one.
- `Resource` must be this bucket or keys of it, `*` only at the end.
- A statement without a principal, an action or a resource is refused: one that denies
  would deny nothing.
- A policy that would let nobody through is stored: the tenant's admin can always
  change it.
- The documentation says in its first sentence that this differs from AWS, where a
  bucket policy can also give rights.

*As built* (step 6, control API and `kiseki-admin`):

- The server reads the text, so every way to set a policy refuses the same. It keeps what it
  understood, with each `Sid` and the `Id`, and writes a text from that when it is asked.
- Policy and list are one sealed record with one change id. A change of the one keeps the
  other, or is refused if somebody changed either meanwhile. So a namespace without a list gets
  no policy: its record would have an empty list that nobody set.
- `replaces` may be left out for a policy, as in AWS: then the last one to set it wins.
- `Version` is `2012-10-17`, `2008-10-17` or missing. Names of actions are the same in upper and
  lower case. `s3:Get*`, `?` and `${…}` are refused, and so is an action that can apply
  to none of the resources that its statement names.
- `bucket/*` speaks of every key and of no root: to list that or to change the namespace's
  rights, a statement names the bucket, as in AWS. `s3:ListBucket` on a key that is no
  directory's name is refused, since nothing would ever ask it.
- The limit of 20 KiB is of the text without white space, so what is shown can be set again.
- The answer says when a policy shuts out requests without an identity, or everybody.

*As built* (step 6, S3): `GetBucketPolicy`, `PutBucketPolicy` and `DeleteBucketPolicy`, for
whoever has `rights` on the namespace.

- **The node that takes the call judges it, and the control plane's leader judges it again**
  in the very state that its change replaces. If somebody changed list or policy meanwhile it is
  judged anew, and refused if it is the policy that they changed. So a right that was taken away
  does not lift a policy, and nobody replaces one that was not there when they asked. An ended
  session can change one as long as the node that it uses has not heard of the end (`I-Acc9`).
- The node asks the leader with an internal call (`ChangePolicyFor`, ADR-025), which changes the
  policy and nothing else: a policy only narrows, and a list could give. The leader takes the
  node's word for who asks, as it does for everything that a node does for its clients. It
  does not take its word that this is the tenant's admin: they use the control API.
- A failed admission of the node is not told to the client as "you may not".
- A policy that would keep its author from changing it again is refused, unless the request says
  `x-amz-confirm-remove-self-bucket-access: true`, as in AWS. It is easy to write one by
  accident: a policy that only allows reading does not allow `kiseki:ChangeRights`.
- The record names the node that took the call, and the identity that it stated, sealed under the
  tenant's key so that the operator cannot read it (D10). **Nothing opens it for the tenant's
  admin yet**: that comes with the audit pipeline (`I-NG7`). A refusal is not in it: that is the deferred class, with step 7's.
- The bucket needs a list, as above; without one the answer says so. Removing a policy that is
  not there succeeds, as in AWS, and nothing is recorded.
- What the control API answers as a note is in the header `x-kiseki-note`.
- A server of a single node keeps no rights, so it answers 501.

### D10. Records

- A change of a list, a policy, a provider, the tenant's settings or the moment
  before which sessions do not count is a policy change (`I-A7`): recorded in the
  tenant's audit log, with the identity, **before** it happens. The operator's view
  has that something changed, not whom or what it names (`I-A3`, `I-Acc8`).
- A refusal for want of a right is a policy-enforcement denial (`I-A7`). It is of the
  deferred class (D29b). It is the record of the refused request itself, one for each
  (`I-NG7` as amended 2026-12-28; until then: equal ones within 10 s are one record
  with a count). Nobody can fill the audit log with them, because each tenant has its room
  and data-plane records go after a time (ADR-009, 2026-12-28).
- A session's record names the provider and the id of the signing key that vouched, and so
  does a denial, since an admin can put in a key of their own (`I-Acc10`).
- Operations carry the identity, sealed, in their record (`I-NG7`). Built for S3, the
  native API with the FUSE mount, NFSv3, NFSv4 and the pNFS data server.

### D11. Client caches

The disk cache of a FUSE mount or SDK is kept apart per identity, by a key derived
from issuer and subject, and a mount of another identity does not open it. An open
is asked of the server every time. Pages of a version that was read with a right may
be shown to the same identity again without asking, until the file is opened anew
(`I-Acc6`).

*As built* (step 4c): no client keeps what a server sent on disk. A mount has no disk
cache, and the cache of the C and Python clients is not connected to a server. The key per
identity comes with the first cache that is. In memory a mount has one identity for as long
as it lives, and its content goes with it.

*Amended 2026-12-31:* the disk cache comes with ADR-031 §12. The server says whose a cache is, in the
answer about the policy: 16 bytes that it derives under a key of the tenant. The client does not
derive them from issuer and subject itself, since who has a list of names could then tell from a
cache whose it is (`I-Acc8`). A file that stays open shows a change after ten seconds at most, also
where the last paragraph but one would let it show the old content until the next `open`.

## Steps

Each has its failing tests, its mutants, a review and a pull request.

| | What | Lemmas |
|---|---|---|
| 1 | Kernel, types, Anneal unit, bridges. Nothing calls it | I-Acc4 |
| 2 | The list in the log, the store, splits, merges, snapshots; the change of rights as an entry | I-Acc7 |
| 3 | The requester in every operation, with the gate on D6's table; objects by their names only; snapshot, rights barrier, decision, refusals; the control plane's settings and lists; dev defaults. before it, the admin's call for objects without a name (D1). Until step 5 the exception of D8 | I-Acc2, 3, 5 |
| 4 | Providers, tokens, native API, FUSE, client cache | I-Acc1, 6 |
| 5 | Short-lived S3 keys. The exception of D8 ends | I-Acc1 |
| 6 | Policies | I-Acc4 |
| 7 | Owner, mode and ACL attribute over NFS and FUSE | I-Acc7 |
| 8 | NFSv3 and NFSv4: a certificate made from a token, with an amendment here | I-Acc1 |
| 9 | NFSv3 and NFSv4: Kerberos, with an amendment here | I-Acc1 |

A lemma is ENFORCED when every surface that exists asks it, so I-Acc1 to 3 and 5 not
before step 9. Before that the obligations' rows name the surfaces that have
it, and stay WIRED.

## Alternatives

- *Judge in the log.* An S3 write is acknowledged before the log has it. A refusal
  there loses an acknowledged write (G52).
- *A lease on rights at each node*, revoked before a change is acknowledged: no round
  per write, but a change of rights would wait for every node, or for a lease to run
  out when a node is away. Changes to rights are rare, so it may be worth it later;
  the barrier's interface allows it.
- *Store sessions in the control plane.* Every login would be a write to the
  control-plane group, and every S3 request would need the record.
- *Certificates of the cluster's CA with an identity.* The operator of the CA could
  then act as anybody in a tenant, against I-T4. As it is, a tenant certificate that
  the operator makes is unidentified and has no rights.
- *Policies that give rights,* as in AWS: a second way to be let in, which a
  directory's owner cannot see from its list. The owner decided against it.

## What this does not do

- It does not protect against whoever is root on the machine that a credential is on
  (A-Acc4), or against the tenant's own provider (A-Acc1).
- It does not hide from one identity that another one is active (D12 (c)).
- **A tenant's admin can act as anybody in the tenant**: they set who vouches, so they can
  enter a signing key of their own and make a token for any name. **So can whoever can make
  a certificate of the cluster's CA with `OU=tenant-admin`.** It was so before (D41). Both
  are recorded in the tenant's audit log, as a change of the provider and with the key's id
  in each session. A tenant that must not trust its operator with this needs a CA of its
  own, which is not planned.
- **Restoring a backup brings back the lists of its time**, as it brings back the content.
  The restore is recorded, and its documentation says to look at the rights.
- Two requests at the same time may each be judged as if the other had not happened
  (clause (Z)). D5 says what the log does with them.

## Amendment (2027-01-02): D7 with rows from several nodes

**Status of amendment**: decided 2027-01-02, **not built** (Phase 32, steps 12, 13 and 18 of `specs/implementation/phase-32-order.md`). Until then: every node has every shard, and a look is one snapshot of one store.

D7 takes the name, the row, its list and the directories above from one snapshot. When no node has all shards, the rows of a look come from several members, each at a moment of its own. The rule that makes it right stays as it is: a look has
everything that the writers of its rows had seen, or it is taken again.

- **Each look has the position of every shard of the namespace,** also of those that are not asked for a row, and a change carries them all. A position that a row names, of a shard that gave none, counts as *behind* and never as met.
- **That a namespace has one log only** is read from the map, and not from the number of answers.
- **A split between two answers:** the old shard says what it gave away and up to where, the new one that it is not there yet. That is *behind*, and not "no such name".
- **Who asks what does not change.** The node that the client talks to judges. The member is told which rows are wanted, and not for whom.

The cost is one question for each bucket and node at a time, which all requests share that were there before it began. With many shards in a bucket it was not measured, and has to be before the release.
