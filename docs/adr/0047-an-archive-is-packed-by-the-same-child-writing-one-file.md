# 0047 — An archive is packed by the same child, writing one file

**Status:** Accepted
**Supersedes:** nothing in an ADR. It moves one line of
[11-non-goals.md](../11-non-goals.md), which declined *creating* an archive.

## Context

A person with a folder to send somebody wants a zip of it, and every desktop
file manager makes one in two presses. Skerry read archives
([0032](0032-an-archive-is-unpacked-by-a-child-that-can-only-write-where-the-files-go.md))
and declined to write them, which sent people to a terminal for the most common
thing done to a folder before it is attached to an email.

Two formats cover what people are asked for: **zip**, which every system opens,
and **tar behind gzip**, which keeps Unix modes and links and is what a Linux
person sends another. Deflate is the compressor for both, and `flate2` with
`crc32fast` is already in `skerry-archive` for reading them.

## Options

**In the window, on a job.** No process to spawn, and the job pool already
walks trees for a copy. It loses on the dependency budget: deflate would bring
`flate2`, `miniz_oxide`, `adler2` and `crc32fast` into the `skerry` binary's
graph, which is a ratchet at its measured floor
([09](../09-performance-budgets.md)), for a feature whose only reason to be in
process is a `fork` nobody can measure.

**The machine's `zip` and `tar`.** No code of ours. It loses on portability —
`zip` is not installed by default on half the distributions in
[06](../06-portability.md) — and on what can be said about a failure: an exit
code and a line of somebody else's `stderr`.

**`skerry-archive`, with two more asks.** The child that reads both formats and
already has deflate writes them too, spawned once per pack as it is once per
unpack.

## Decision

**`skerry-archive` packs.** The wire gains `PackZip` and `PackTarGz`. A request
names the archive, the folder the entries are in, and their names; the child
answers with the progress records and the final record an unpack already uses.

**The host makes the archive, and the child can write only it.** The window
creates the file empty under a free name (`photos.zip`, then `photos 2.zip`),
then starts the child confined to *reading the named entries* and *writing that
one file* — a new `Role::Packing` with no right to create anything, start
anything or stamp anything. Landlock grants write on a single file, which is all
a pack needs. Nothing is followed through a link: a link goes in as a link.

**A tar is ustar with pax for what ustar cannot hold**; **a zip is deflate with
Zip64 where a number overflows**, each local header patched in place after its
data so no data descriptor is needed. Entries are walked in name order, so the
same folder packs to the same bytes.

**One undo entry, and the redo is the queue's.** `Change::Packed` is undone by
trashing the archive; like an unpack, it is redone by the queue rather than by
`sk_fs::ops::apply`, because redoing it means the child again. A pack that does
not finish removes its file: half an archive is not something anybody can open,
so unlike a stopped unpack there is nothing to keep.

**Two commands rather than one that asks.** `Compress to .zip` and `Compress to
.tar.gz`, beside Extract on the row menu behind one `Compress` row. The archive
is named after the one thing packed, or `Archive` for several, and a person
renames it.

## Consequences

- The non-goal narrows to what it was about: adding to an archive, encrypting
  one or repairing one is still the program this declines to be.
- No other formats. 7z, xz and zstd are writable by machines that have them, and
  a person who wants one has the program that makes it.
- No compression level and no password. A setting for either is a setting
  nobody reads, and a zip password is the encryption the format is known for
  not having.
- A pack is CPU-bound in one process: deflate runs at roughly the speed of one
  core, and `Role::Packing` allows an hour of CPU rather than an unpack's ten
  minutes, because the bytes are the person's own.
