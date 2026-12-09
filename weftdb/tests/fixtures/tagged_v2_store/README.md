# Tagged layout-2 segment store fixture

`root/` is a segment store root exactly as WeftDB 0.4.3 wrote it at commit `49e8bba`
(`main`, 2026-12-09), through the public `SegmentStore::ingest` only. It is the tagged
store fixture of TAG-12 (#341): the first checked-in store that holds tagged series.

- The store is at layout 2, with every migration through `0008_upsert_keys` applied
  (`STORE_FORMAT`).
- `segment_index.db` records every frame by an absolute path into
  `/var/tmp/weft-tagged-v2-fixture/root/segments/`, the root it was written in, which
  does not exist on a test host. A reader finds the frames only by resolving those paths
  against the root it opened.
- Frames are named `{aspect}~g{gen}~p{id}.weftseg`. A tagged frame carries its series
  key in the frame envelope, and the `series` catalog maps each key to the id the aspect
  gave it.
- The four control-plane databases are in MVCC mode, with their committed rows still in
  the `-log` files (no checkpoint ran before the store closed). `LOCK` and
  `LOCK.holder` were left out.

It holds the aspects `cpu` (series 0; `{dc=x,host=a}` with a dense and a paged frame;
`{dc=x,host=b}` with a second batch that rewrites two of the first's instants and adds
one; `{dc=y,host=c}` with nulls) and `mem` (`{host=a}` and `{host=b}`), as written by
`write_tagged_layout` in `weftdb/tests/tagged_store_fixture.rs`.

`expected_reads.txt` is what `fixture_reads` (same file) returned on that build. The
test `the_checked_in_tagged_store_reads_what_its_writer_read` copies `root/` to a
temporary directory, opens it three times, and requires every open to read exactly that
text without rewriting a frame. `a_fresh_store_written_the_same_way_reads_the_same`
requires a store written now to read the same text.

Keep these files as they are. The point of the fixture is that a later build must still
read what this one wrote. Replace it (with the ignored
`regenerate_the_tagged_store_fixture`) only for an on-disk change that is deliberate
and recorded in `DECISIONS.md` and `UPGRADING.md`, and keep the old one beside it.
