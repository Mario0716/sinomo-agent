# sinomo-dfs-migration

This R1 component stands between stored DFS state and the current DFS crate. It
converts a metadata shard that has no storage record, and it refuses stored
state in a storage format that has no conversion.
The current DFS crate contains the current execution and storage path.

Main and Embedded hosts register the migration provider before opening DFS
storage. The provider advances bounded work when a unit it owns is touched;
Shadow hosts do not convert or publish. Progress, original source bytes and
source digests survive restart.
Preparation that is still pending when the component mounts resumes in the
initial startup-recovery generation under the same data owner; it does not
fail the mount.

Each metadata shard converts on its own, driven by its primary from its own
copy. A shard with no storage record is old storage that this component owns,
and it stays closed until its conversion activates; the filesystem's other
shards keep serving. The primary records the attempt Converting in the shard's
storage record before it reads what the other shards contribute to its counts.
It builds a hidden current candidate, seals it into the attempt, installs it on
the members the shard's install rule names and activates it with one
transaction on the shard's own keys. Native installation binds the actual
source cut, the attempt's serving record, physical storage ownership and exact
comparisons of the shard's own keys; nothing writes the filesystem
configuration or advances its catalog generation. A serving change supersedes
the attempt, and the next primary converts again from its own copy. When a
closed shard's primary is lost, a member converts from its own copy in its
place, and its activation also makes it primary at the next epoch.

Current metadata snapshots use storage format 14; their operation journal uses
the V7 prepare/commit family. No earlier storage format has a conversion: a
metadata copy, content root, local-state record, routing cache or
configuration record written in one is refused with an error that names it,
and is recreated. Incompatible daemon versions must be upgraded.
