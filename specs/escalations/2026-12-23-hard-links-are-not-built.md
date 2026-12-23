# Hard links are specified and not built

**Status:** OPEN. The NFS server refuses LINK since 2026-12-23 (architect default; the owner may
reverse it).
**Found:** 2026-12-23, in the reviews of the logged NFS rename (I-V2, slice 2).
**Layer that is wrong:** the code. ADR-013 supports hard links within a namespace, and that stands.

Until now NFS LINK answered OK and put a second name in the memory of the node that got it:
- no other node had the name, and a restart lost it;
- `ln tmp final; rm tmp` deleted the object, so `final` could not be read any more.

A logged rename would have added one more: it replaces its target in the log, so a rename onto one
of the names would have deleted the object under the other.

The cause is in the model: an object has one name in the log, and binding a second one drops the
first. Two attempts to keep the in-memory names in step with the log were each refused in review
with a new way to lose data. A refusal is an error the client sees, and the RFCs allow it
(RFC 8881 section 18.9, RFC 1813 section 3.3.15).

**What building it takes:** a delta that adds a name to an object; a composition row with several
names; a delete by name that removes the object with its last name only, on every surface (S3
DELETE and NFS REMOVE both delete the object today); and a write through one name that the others
see, since NFS stores a new object on every flush and binds the name to that.
