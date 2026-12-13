# Synchronization, recovery, and file contents

Russian version: [synchronization.ru-RU.md](./synchronization.ru-RU.md).

## Artifact state

Inter compares three states of every file: upstream, previously synchronized
(base), and local. Blob contents, entry kind (regular file or symbolic link),
and executable mode are compared. A type or mode change is therefore not treated
as an unchanged file merely because its contents match.

The lock file stores the resolved source commit and a separate base commit for
every exact `source + remote + target` mapping. A new or changed mapping does
not inherit another artifact's base. Older lock files remain readable and gain
artifact entries after the next successful synchronization.

## Git filters and written contents

Both backends write upstream blob contents without smudge filters or line-ending
conversion. The sparse backend uses a scratch checkout for path selection but reads original blobs for output. Local regular files are compared using `git hash-object --path`
with the project's Git attributes. Clean filters, CRLF/LF conversion, and
`working-tree-encoding` therefore do not create false local modifications. If
Git cannot apply the filters, Inter logs a warning and compares raw content.

## Failure recovery

Before writing, Inter saves affected files, directory trees, and the lock file in
`.git-inter/journal.preparing`, then atomically activates the journal as
`.git-inter/journal.active`. An ordinary failure triggers rollback. Recovery keeps the saved copies until the complete state has been restored, so interrupted recovery can be repeated safely. After an abrupt process termination, the next `sync` restores the saved state before reading the lock file.

Do not run multiple Inter processes in the same project concurrently, and do
not delete an active journal before recovery.

## Paths and platforms

For portable and safe configurations, Inter rejects `..`, `.git` aliases,
alternate data streams, reserved Windows device names, trailing dots or spaces,
and backslashes in repository paths. Artifact targets cannot use the internal
`.git-inter` directory. Artifact target overlap checks are case-insensitive.

Executable bits are preserved on Unix and ignored for local comparisons on
Windows. Windows symbolic links are created when permitted; otherwise Inter
writes a regular file containing the target text, matching Git's
`core.symlinks=false` behavior. Non-UTF-8 repository paths and submodule entries
are rejected rather than silently omitted.
