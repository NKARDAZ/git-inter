# Synchronization, recovery, and file contents

Russian version: [synchronization.ru-RU.md](./synchronization.ru-RU.md).

## Artifact state

Inter compares three states of every file: upstream, previously synchronized
(base), and local. Blob contents, entry kind (regular file or symbolic link),
and executable mode are compared. A local file matches an expected blob when
either its raw bytes or its content after Git's clean filters hash to it. On
Windows a file holding a link target counts as a link only while creating symbolic
links is not permitted. A type or mode change is therefore not treated
as an unchanged file merely because its contents match.

The lock file stores the resolved source commit and a separate base commit for
every exact `source + remote + target` mapping. A new or changed mapping does
not inherit another artifact's base. Older lock files remain readable and gain
artifact entries after the next successful synchronization. After a `preserve`
run every artifact advances its base to the resolved commit. Paths whose local
changes were preserved are recorded separately (`hold_root` and `hold` lines): they
keep the base they really belong to, so that upstream removals and later changes
are compared against the state that was actually synchronized, while all other
files follow the new commit. If an existing base commit cannot be loaded, the
synchronization fails instead of silently discarding that history; the message
names the lock section to delete in order to start from a clean base.

Empty local directories count as local additions: a directory that contains
anything beyond the unmodified base files is never removed automatically.

Artifacts with `mode = mixed` may share a target directory. Each mapping keeps its
own base and only deletes what it synchronized itself. Before anything is written,
the paths claimed by all mixed artifacts are checked for collisions, including a
file that would have to be a directory.

A file or directory is replaced automatically during an upstream file/directory
type transition only when the complete affected local state matches the base.
Local additions, modifications, and non-UTF-8 local names make it a conflict
subject to the configured policy. A preserved or rejected blocking ancestor
suppresses operations on all of its descendants.
A link to a directory (or a junction) in the way is never replaced
automatically, whatever the policy.

## Git filters and written contents

Both backends write upstream blob contents without smudge filters or line-ending
conversion. The sparse backend uses a scratch checkout for path selection but reads original blobs for output. Local regular files are compared using `git hash-object --path`
with the project's Git attributes. Clean filters, CRLF/LF conversion, and
`working-tree-encoding` therefore do not create false local modifications. If
Git cannot apply the filters, Inter logs a warning and compares raw content.
For sources in the SHA-256 object format the hash is computed through the cache
repository of the source with the project as its work tree, because Git cannot
hash in another object format inside an existing repository.
Attributes are read from the project's current working tree and index, not from
the upstream commit. Keep the project's attribute configuration compatible with
the imported files; differing upstream attributes are not applied to output.

## Failure recovery

Before writing, Inter saves affected files, directory trees, and the lock file in
`.git-inter/journal.preparing`, then atomically activates the journal as
`.git-inter/journal.active`. An ordinary failure triggers rollback. Recovery keeps the saved copies until the complete state has been restored, so interrupted recovery can be repeated safely. After an abrupt process termination, the next `sync` restores the saved state before reading the lock file.

A second Inter process in the same project is refused while one is running
(`.git-inter/run.lock`; delete it only if no such process exists). Do not
delete an active journal before recovery. Recovery removes only the directories
that the interrupted run created, and `--dry-run` never performs a recovery. On Unix, journal files and
directory updates are synchronized to storage before activation and completion;
on other platforms, durability depends on the filesystem's rename and flush
semantics. Recovery of Windows symbolic links uses the same regular-file
fallback as synchronization when link creation is not permitted.

## Paths and platforms

Inter always rejects `..`, `.git` aliases (including `git~1`, trailing dots or
spaces and Unicode characters that HFS+ ignores), control characters and
backslashes in repository paths. Names that only Windows cannot represent
(reserved device names, alternate data streams, trailing dots or spaces) are
rejected when Inter runs on Windows. Artifact targets cannot use the internal
`.git-inter` or `.git` directories. Artifact target overlap checks use Unicode
uppercase folding; this is not identical to Windows NTFS case folding for every
non-ASCII name, so portable configurations should avoid names distinguished
only by case. Repository entries that map to colliding local paths are rejected.

Symbolic links above the project directory are resolved once at start. Inter does
not traverse symbolic links or Windows junctions inside the project, cache, lock,
or journal parent directories. Such a path is rejected before
writing or deleting through it. A symbolic link at a file destination is
replaced as a link; its target is not overwritten. Temporary files use unique
names and never remove an existing file to make room.

Executable bits are preserved on Unix and ignored for local comparisons on
Windows. Windows symbolic links are created when permitted; otherwise Inter
writes a regular file containing the target text, matching Git's
`core.symlinks=false` behavior. Non-UTF-8 repository paths and submodule entries
are rejected rather than silently omitted.
