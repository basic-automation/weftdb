# Upstream defect reports: `parquet` and `arrow-buffer` 60.0.0 panics reachable from untrusted Parquet files

> **Status:** Draft for posting upstream.
> **Do not post these issues to the apache/arrow-rs repository from an agent — a human posts them.**
> This document makes the owner's part one paste-and-submit per section.
>
> Tracked at (WeftDB internal) ROADMAP.md ROB-9 line, `docs/roadmap-notes.md:367`.

## Re-check on 60.3.0 (2026-12-27): Reports 1–3 no longer reproduce

arrow-rs 60.3.0 reached crates.io on 2026-12-26. Its release notes list
[#12189](https://github.com/apache/arrow-rs/pull/12189) and
[#12369](https://github.com/apache/arrow-rs/pull/12369), the two fixes the 60.2.0 re-check
below was waiting for. The workspace now resolves every `arrow-*` crate and `parquet` at
60.3.0. The routine re-ran the same scratch probe twice, once on the 60.2.0 lock as a
control and once on 60.3.0:

| Lock | Mutants | Contained panics | By message |
|---|---|---|---|
| 60.2.0 (control) | 14,156 | **11** | 9 `column start and length should not be negative`, 2 `Decoder for dict should have been set` |
| 60.3.0 | 14,156 | **0** | none |

Neither run had a panic that escaped `read_parquet`'s containment. The `byte_range` assert
that carried Report 2's message is still in 60.3.0 (`parquet/src/file/metadata/mod.rs:1164`),
but #12369 now refuses the negative offsets earlier, so this corpus no longer reaches it.
The dictionary slot now answers `missing dictionary page for column`
(`parquet/src/column/reader/decoder.rs:371`).

**What is left to file:** only Report 4, and only as library hardening. The
`BitChunks::new` assertion moved with `bit_chunk_iterator` into the new `arrow-bit-utils`
crate ([#12517](https://github.com/apache/arrow-rs/pull/12517)) and is still there
(`arrow-bit-utils/src/bit_chunk_iterator.rs:261-264`, 60.3.0). No WeftDB input reached it on
60.2.0 or 60.3.0. [#12498](https://github.com/apache/arrow-rs/issues/12498), the
`FIXED_LEN_BYTE_ARRAY` twin of Report 3, was still open on 2026-12-27. WeftDB writes no
such column, and this corpus did not reach it.

`read_parquet`'s `catch_unwind` stays, because it is the boundary for any decoder panic
upstream has not yet fixed. Logs:
`/mnt/deepmem/Development/weftdb-routine/runs/20261227-025755/parquet-probe-60.2.0.log` and
`…/parquet-probe-60.3.0.log`.

## Re-check on the pinned 60.2.0 (2026-12-23)

On 2026-12-23 the workspace resolved every `arrow-*` crate and `parquet` at **60.2.0** (the newest on
crates.io that day), not the 60.0.0 the reports below were written against. On that
date the routine ran ROB-9's mutation corpus from `weft-arrow-store/tests/parquet_mutation.rs`
against `weft_arrow::read_parquet`. It used the same five byte substitutions at every offset,
every truncation and 2,048 seeded multi-byte mutants, 14,156 in all on a 2,127-byte golden file.
It counted the errors whose text carries `read_parquet`'s panic-containment prefix, so every
count below is a panic inside the decoder that `catch_unwind` caught. The probe was a scratch
test and is not committed.

| Report | Panics on 60.2.0 (of 14,156) | Upstream on 2026-12-23 | What is left to file |
|---|---|---|---|
| 1 — `offset + len out of bounds` | **0** | #11691, fixed by #11700, released in 60.2.0 | Nothing |
| 2 — `column start and length should not be negative` | **9** | [#6255](https://github.com/apache/arrow-rs/issues/6255) **closed 2026-12-08** by [#12369](https://github.com/apache/arrow-rs/pull/12369) ("Closes #6255": negative data-page and dictionary-page offsets and compressed sizes are now rejected when the metadata is admitted); merged to `main`, **not yet released** | Nothing: wait for the release after 60.2.0 |
| 3 — `Decoder for dict should have been set` | **2** | [#12129](https://github.com/apache/arrow-rs/issues/12129) **closed 2026-12-13** by [#12189](https://github.com/apache/arrow-rs/pull/12189); on `main` the slot now answers `missing dictionary page for column` (`parquet/src/column/reader/decoder.rs:371`); **not yet released**. [#12498](https://github.com/apache/arrow-rs/issues/12498) (the `FIXED_LEN_BYTE_ARRAY` twin) is still open | Nothing: wait for the release |
| 4 — `BitChunks::new` assertion | **0** reached from this corpus | The assertion is still in 60.2.0 (`arrow-buffer/src/util/bit_chunk_iterator.rs:260-261`) | Only this one, and only as library hardening: no WeftDB input reached it on 60.2.0 |

The 11 panics that remain, 9 of Report 2 and 2 of Report 3, are both fixed on arrow-rs `main`,
which was 240 commits ahead of the 60.2.0 tag on 2026-12-23. Third parties filed both. The
first release that carries #12189 and #12369 should take both counts to zero; re-run the
probe on that bump to confirm it. Until then `read_parquet`'s containment answers each one as
`400 bad_request`, as the 2026-11-05 ROB-9 entry in `DECISIONS.md` records.

The rest of this document is the 2026-12-01 draft, kept as written. Its line numbers are
60.0.0's.

## Preamble

**Crate versions actually in use.** WeftDB pins its arrow crate dependency tree via
`Cargo.lock`. The crates relevant to these reports are:

| crate | version |
|---|---|
| `arrow-array` | 60.0.0 |
| `arrow-buffer` | 60.0.0 |
| `arrow-cast` | 60.0.0 |
| `arrow-cmp` | 60.0.0 |
| `arrow-data` | 60.0.0 |
| `arrow-flight` | 60.0.0 |
| `arrow-ipc` | 60.0.0 |
| `arrow-ord` | 60.0.0 |
| `arrow-schema` | 60.0.0 |
| `arrow-select` | 60.0.0 |
| `parquet` | 60.0.0 |

(No top-level `arrow` crate is a direct dependency — the `arrow-*` split crates below it
are what appear in the lock file.)

**Containment, not elimination.** WeftDB found these panics during Phase-12 ROB-9 mutation
harnessing. Before the decision recorded at `DECISIONS.md:6608` (2026-11-05), a malformed
Parquet body that triggered one of these panics would reach ROB-3's panic boundary and be
answered with `500 commit_failed` — a client's malformed file reported as a server failure.
Since that decision, `weft_arrow::read_parquet` wraps the Parquet decode inside
`catch_unwind` and converts a downstream panic to `ConvertError::Parquet(…)`, which the
ingest classifier maps to `400 bad_request`. The panics are therefore **contained** in
WeftDB, but they are still latent crashes for any other application that feeds untrusted
Parquet bytes to `parquet` 60.0.0 without such a guard.

**How reproducers were generated.** Every reproducer below is a deterministic one-byte
mutation (xor 0x01, xor 0x80, set 0x00, set 0x7f, set 0xff) of a valid WeftDB-written
Parquet file, found by the test in `weft-arrow-store/tests/parquet_mutation.rs`. The test
feeds every one-byte substitution, every truncation, and 2,048 seeded multi-byte mutants
to `weft_arrow_store::decode_parquet_columns_strict` and requires every mutant to either
decode or return an error — never panic. 15 of the 14,161 mutants panicked inside
`parquet` 60.0.0, and they fell into the three message classes below. The
`arrow-buffer` panic was seen separately when 4,070 one-bit mutants were posted to a
running server and hit `bit_chunk_iterator.rs:235`.

---

## Report 1: `parquet` — panic "offset + len out of bounds" reading definition levels

### Suggested upstream title

`parquet`: panic (`BitChunks::new`) reading a bit-packed definition-level run that exceeds the page data

### Affected versions

`parquet` 60.0.0 (and earlier), `arrow-buffer` 60.0.0. The panic is raised inside
`arrow-buffer` and reaches it from `parquet`'s definition-level **read** path; the exact
call chain is traced below.

### Panic text

```
offset + len out of bounds
```

The panic is at `arrow-buffer/src/util/bit_chunk_iterator.rs:234` (tag 60.0.0,
[source](https://github.com/apache/arrow-rs/blob/60.0.0/arrow-buffer/src/util/bit_chunk_iterator.rs#L233-L235)):

```rust
pub fn new(buffer: &'a [u8], offset: usize, len: usize) -> Self {
    let end = offset.checked_add(len).expect("offset + len out of bounds");
    assert!(ceil(end, 8) <= buffer.len(), "offset + len out of bounds");
```

`checked_add` returns `Option<usize>`, and `.expect()` panics if `offset + len`
overflows a `usize`; the `assert!` on the next line panics if `ceil(end, 8)` runs past
the buffer. In 60.0.0 that message comes **only** from `BitChunks::new`, so whichever
caller is blamed has to arrive here. Checked against the 60.0.0 source, the caller that
does is the **read** path of `parquet`'s definition-level decoder:

```text
PackedDecoder::read                 parquet/src/arrow/record_reader/definition_levels.rs:438
  → BooleanBufferBuilder::append_packed_range   arrow-buffer/src/builder/boolean.rs:293
  → apply_bitwise_binary_op                     arrow-buffer/src/bit_util.rs:223
  → byte_aligned_bitwise_bin_op_helper          arrow-buffer/src/bit_util.rs:388
  → BitChunks::new(...)                          arrow-buffer/src/bit_util.rs:409   ← panics here
```

`PackedDecoder::read` calls `buffer.append_packed_range(offset..offset + to_read,
self.data.as_ref())`; when the run header declares more bits than the page data holds,
the bit widths handed down that chain put `offset + len` past the end of `self.data`.

The sibling **skip** path (`PackedDecoder::skip`, `definition_levels.rs:472`) does take a
different route — it constructs `UnalignedBitChunk::new(self.data.as_ref(), offset,
to_skip)` (`arrow-buffer/src/util/bit_chunk_iterator.rs:42`), and in 60.0.0 that function
contains **no** call to `BitChunks::new`. Its own hazard is one line into the body, at
`bit_chunk_iterator.rs:57`:

```rust
let buffer = &buffer[byte_offset..byte_offset + bytes_len];
```

which panics with a slice range-index message (`range end index … out of range … for a
slice with length …`), not with `"offset + len out of bounds"`. It is therefore a
*different* panic class and is **not** what this report files.

The harness records panic **messages**, not per-mutant call sites, so this attribution is
by message class: the mutants whose text was `"offset + len out of bounds"` went through
`BitChunks::new`, which in `parquet` 60.0.0 means the read chain above.

### How to regenerate the failing input

Run the mutation harness in `weft-arrow-store/tests/parquet_mutation.rs`:

```rust
// The "golden" file is a real WeftDB-written Parquet file containing
// two row groups of a typed decimal column with nulls.
let golden = golden();   // defined in parquet_mutation.rs
for offset in 0..golden.len() {
    for substitute in [|b| b ^ 0x01, |b| b ^ 0x80, |_| 0x00, |_| 0x7f, |_| 0xff] {
        let mutant = golden.clone();
        mutant[offset] = substitute(mutant[offset]);
        if mutant[offset] == golden[offset] { continue; }
        // decode_parquet_columns_strict(mutant, true) and (mutant, false) — must not panic
    }
}
```

The exact mutant that triggers this specific panic depends on which byte and which
substitution produces a definition-level bit-packed run header whose declared length
exceeds the remaining page data. The `.parquet` file is a **one-byte edit** of a valid
file, so it can be attached to an upstream issue as-is. A maintainer who wants to
reproduce can check out `weftdb` (basic-automation/weftdb), build the test crate
`weft-arrow-store`, and run:

```sh
cargo test -p weft-arrow-store --test parquet_mutation -- --filter every_mutant
```

To reproduce without the full harness, a small standalone program that crafts a Parquet
file with a definition-level bit-packed run header declaring more bits than the column
chunk's page data contains will trigger the same path.

### What the decoder should do instead

Return `Err(ParquetError::EOF("…"))` (or a similar typed error), not panic. The caller
has no way to validate the internal consistency of a Parquet page's encoding metadata
before calling `BitChunks::new` — the data is attacker-controlled.

### Severity

**Reachable from untrusted Parquet files.** A remote client that sends a malformed
Parquet body to any server that decodes it with `parquet` 60.0.0 (or earlier) can crash
that server. The only prerequisite is a nullable column whose definition levels contain a
bit-packed run with a corrupt length header. No special privileges or file-system access
are required.

### Upstream duplicate status

**Already reported and fixed.** This is tracked as
[apache/arrow-rs#11691](https://github.com/apache/arrow-rs/issues/11691) (closed
2026-10-29 by
[PR #11700](https://github.com/apache/arrow-rs/pull/11700), merged into `main` and
released in `parquet` 60.2.0). The fix is **not present** in 60.0.0 (which WeftDB pins)
or 60.1.0; it first shipped in 60.2.0.

A WeftDB duplicate check confirms the message is the same (`"offset + len out of bounds"`)
and the root cause is the same: a truncated bit-packed run whose header over-declares its
length. What #11700 changes is *where* the bad length is caught — it adds a bounds check
in `PackedDecoder` itself (`parquet/src/arrow/record_reader/definition_levels.rs`, the
hunk beginning near `:333`, computing `let packed_bytes = num_values / 8;`) so a
truncated run is rejected before either the read or the skip path can pass a bad length
downstream, and its regression test
`test_truncated_definition_level_bitpacked_run_returns_error`
(`parquet/src/arrow/arrow_reader/tests/column_reader.rs`) shortens a definition-level
payload while leaving the packed-run header intact, asserting the error
`unexpected end of file whilst decoding definition levels bit-packed run`.

**This report is filed to confirm the duplicate mapping, not to re-report.** Two things
still want an upstream answer, and they are the reason Report 4 exists separately: that
guard sits above both paths, but `BitChunks::new` remains a public `arrow-buffer` API
that panics on out-of-range `offset + len`, and the skip path's own slice-index panic at
`bit_chunk_iterator.rs:57` is a separate reachability question from the same corrupt
header.

---

## Report 2: `parquet` — panic "column start and length should not be negative"

### Suggested upstream title

`parquet`: panic (`ColumnChunkMetaData::byte_range`) when file metadata contains a negative column offset or compressed size

### Affected versions

`parquet` 60.0.0 (and earlier). Still present on `main` as of 2026-11-08
([confirmed](https://github.com/apache/arrow-rs/issues/6255#issuecomment-2468842445)),
on 60.1.0 and 60.2.0.

### Panic text

```
column start and length should not be negative
```

The panic is at `parquet/src/file/metadata/mod.rs:1042` (tag 60.0.0,
[source](https://github.com/apache/arrow-rs/blob/60.0.0/parquet/src/file/metadata/mod.rs#L1032-L1043)):

```rust
/// Panics if the column start offset or the compressed size is negative
pub fn byte_range(&self) -> (u64, u64) {
    let col_start = match self.dictionary_page_offset() {
        Some(dictionary_page_offset) => dictionary_page_offset,
        None => self.data_page_offset(),
    };
    let col_len = self.compressed_size();
    assert!(
        col_start >= 0 && col_len >= 0,
        "column start and length should not be negative"
    );
    (col_start as u64, col_len as u64)
}
```

The fields `dictionary_page_offset`, `data_page_offset` and `compressed_size` are
`i64` values deserialised from the Parquet file's metadata footer. An attacker who
controls the file bytes can set any of these to a negative `i64`. The `assert!`
converts that into a panic rather than a recoverable error.

### How to regenerate the failing input

Using the same mutation harness as Report 1, a mutant that flips a byte in the
Thrift-encoded file footer such that a column chunk's `data_page_offset` or
`compressed_size` field becomes negative will trigger this assertion. Because the
file is constructed by making a one-byte edit of a valid `.parquet` file, the
mutant can be attached to an issue directly.

Alternatively, a standalone reproducer (based on the one from upstream issue #6255
comments):

```rust
// Read a valid Parquet, locate the footer, binary-patch column 0's
// data_page_offset to a negative i64 value (e.g. byte 0x80 of a varint),
// then open it with SerializedFileReader and read data.
// Panics at the assert! in metadata/mod.rs:1040-1043, message on :1042.
```

### What the decoder should do instead

`byte_range()` should be fallible: return `Option<(u64, u64)>` or
`Result<(u64, u64)>` and let the caller decide whether to propagate the error.
The calling code in `ColumnChunkReader` and `PageReader` should treat a negative
offset or length as a corrupt-file error.

### Severity

**Reachable from untrusted Parquet files.** Any application that reads Parquet file
metadata with `parquet` 60.0.0 can be crashed by a file whose footer contains negative
column-chunk offsets or sizes. The panic fires before any data is decompressed, so even
a single-column-heuristic reader is vulnerable.

### Upstream duplicate status

**No existing issue tracks this as a bug.** Upstream issue
[#6255](https://github.com/apache/arrow-rs/issues/6255) (open, filed 2024-08-15 as a
feature request titled "Check valid byte_range in parquet Column Chunk reading?")
discusses adding validation for `byte_range` offsets/sizes. However, as of the last
comment (2026-11-08, "This still panics on 60.1.0"), the topic remains a feature
request with no fix merged. **This is the same root cause but framed as a panic bug,
not a feature gap.** No upstream PR addresses it.

### Exact line numbers per tag

The assertion is `ColumnChunkMetadata::byte_range()`'s
`assert!(col_start >= 0 && col_len >= 0, "column start and length should not be negative")`.
Checked against each tag with
`gh api "repos/apache/arrow-rs/contents/parquet/src/file/metadata/mod.rs?ref=<tag>" --jq .content | base64 -d`:

| ref | message-string line |
|---|---|
| 60.0.0 | `metadata/mod.rs:1042` (the `assert!` spans `:1040-1043`) |
| 60.1.0 | `:1045` |
| 60.2.0 | `:1155` |
| `main` as of 2026-12-01 | `:1155` |

So the panic is still reachable on the current 60.x line and on `main`; only the
line numbers move.

---

## Report 3: `parquet` — panic "Decoder for dict should have been set"

### Suggested upstream title

`parquet`: panic "Decoder for dict should have been set" when a primitive column's data page is dictionary-encoded but no dictionary page was read

### Affected versions

`parquet` 60.0.0 (and earlier). Still present on `main` as of 2026-12-01.

### Panic text

```
Decoder for dict should have been set
```

The panic is at `parquet/src/column/reader/decoder.rs:213` (tag 60.0.0,
[source](https://github.com/apache/arrow-rs/blob/60.0.0/parquet/src/column/reader/decoder.rs#L200-L215)):

```rust
let decoder = if encoding == Encoding::RLE_DICTIONARY {
    self.decoders[encoding as usize]
        .as_mut()
        .expect("Decoder for dict should have been set")
```

`ColumnValueDecoderImpl::set_data` calls `.expect()` on the dictionary decoder slot.
If the column chunk has no dictionary page (e.g. because the dictionary page header's
type was changed), this panics.

### How to regenerate the failing input

The mutation harness in `weft-arrow-store/tests/parquet_mutation.rs` hits this via
a one-byte substitution that corrupts the dictionary page header. The equivalent
standalone reproducer (from upstream issue #12129):

```rust
// 1. Write a dictionary-encoded Int32 column to a Parquet buffer.
let column = Int32Array::from(vec![7, 8, 7, 8]);
let batch = RecordBatch::try_from_iter([("i", Arc::new(column) as _)]).unwrap();
let mut bytes = Vec::new();
let mut writer = ArrowWriter::try_new(&mut bytes, batch.schema(), None).unwrap();
writer.write(&batch).unwrap();
writer.close().unwrap();

// 2. Locate the dictionary page header and change its type from DICTIONARY_PAGE (2)
//    to INDEX_PAGE (1). The reader skips it as an index page.
let reader = SerializedFileReader::new(Bytes::from(bytes.clone())).unwrap();
let offset = reader.metadata().row_group(0).column(0)
    .dictionary_page_offset().unwrap() as usize;
assert_eq!(&bytes[offset..offset + 2], &[0x15, 0x04]); // zigzag(2) = 0x04
bytes[offset + 1] = 0x02;  // zigzag(1) = INDEX_PAGE

// 3. Read — panics at decoder.rs:213 instead of returning Err.
let reader = ParquetRecordBatchReaderBuilder::try_new(Bytes::from(bytes))
    .unwrap().build().unwrap();
for batch in reader { … }
```

### What the decoder should do instead

Return `Err(ParquetError::General("missing dictionary page for column"))` (or
similar), not panic. The byte-array readers already handle this case, in 60.0.0 at
`byte_array_dictionary.rs:409` (`.ok_or_else(|| general_err!("missing dictionary
page for column"))?`), and in `byte_array.rs` on both entry points: `:319` in
`ByteArrayDecoder::read` and `:338` in `ByteArrayDecoder::skip`.

### Severity

**Reachable from untrusted Parquet files.** Any application that reads primitive
Parquet columns (Int32, Int64, Float64, etc.) from untrusted files can be crashed
by this single-byte change to the dictionary page header. No special privileges
required.

### Upstream duplicate status

**Already reported.** This is tracked as
[apache/arrow-rs#12129](https://github.com/apache/arrow-rs/issues/12129) (open,
filed 2026-11-08). The panic message matches exactly. The related
[#12498](https://github.com/apache/arrow-rs/issues/12498) (open, filed 2026-11-29)
reports the same class of bug for `FIXED_LEN_BYTE_ARRAY` columns in the Arrow
reader path (`fixed_len_byte_array.rs`). **This report confirms the duplicate
mapping. The upstream owner should reference #12129.**

**Not fixed yet.** No PR has been merged. The issue is still open.

---

## Report 4: `arrow-buffer` — panic at `BitChunks::new` assertion `bit_chunk_iterator.rs:235`

### Suggested upstream title

`arrow-buffer`: panic `"offset + len out of bounds"` assertion in `BitChunks::new` when a caller supplies `offset + len` that overflows a `usize` or exceeds `buffer.len()`

### Affected versions

`arrow-buffer` 60.0.0. The same `bit_chunk_iterator.rs` file on `main` (tag 60.2.0
and tip-of-main) still contains the same code.

### Panic text

The assertion at `arrow-buffer/src/util/bit_chunk_iterator.rs:235` (tag 60.0.0):

```rust
let end = offset.checked_add(len).expect("offset + len out of bounds");
assert!(ceil(end, 8) <= buffer.len(), "offset + len out of bounds");
```

Two panics from one location:

1. **Line 234**: `checked_add(len).expect("offset + len out of bounds")` — panics if
   `offset + len` overflows `usize`.
2. **Line 235**: `assert!(ceil(end, 8) <= buffer.len(), …)` — panics if
   `ceil(end, 8) > buffer.len()`.

In WeftDB's testing, this was hit when 4,070 one-bit mutants (each a single byte
flip of a valid Parquet file) were posted to a running server. The incoming Parquet
bytes are fed to the decoder, which calls through to `BitChunks::new` with an
`offset` and `len` derived from corrupt page metadata, and the assertion fires. In
60.0.0 that caller is `byte_aligned_bitwise_bin_op_helper`
(`arrow-buffer/src/bit_util.rs:409`), reached from `PackedDecoder::read`
(`parquet/src/arrow/record_reader/definition_levels.rs:438`) through
`BooleanBufferBuilder::append_packed_range` (`arrow-buffer/src/builder/boolean.rs:293`)
and `apply_bitwise_binary_op` (`arrow-buffer/src/bit_util.rs:223`) — the same chain traced
in Report 1, which is why the two reports share a message and a fix conversation while
asking for different things.

### How to regenerate

The mutation test at `weft-arrow-store/tests/parquet_mutation.rs` generates every
one-byte substitution of a valid Parquet file. Several of those mutated files cause
`decode_parquet_columns_strict` to call `BitChunks::new` with out-of-bounds
arguments. The test captures panics via `catch_unwind`; to observe the raw panic,
run any of the ~15 mutants that trigger a panic and remove the `catch_unwind` guard.

### What the decoder should do instead

`BitChunks::new` should not panic. It is a library utility called from multiple
decoders (`parquet`, `arrow-cast`, etc.) that receive attacker-controlled parameters.
The constructor should validate its inputs and, if they are invalid, either return
`Result<Self>` or document that callers must pre-validate. Since changing the
constructor signature is a breaking change, the callers (especially `parquet`'s
definition-level decoder) should validate `offset` and `len` before calling
`BitChunks::new`.

### Severity

**Reachable from untrusted Parquet files.** Same root cause as Report 1 (both fire
at `BitChunks::new`). This variant is triggered when the overflow produces an `end`
value whose `ceil` still passes the `checked_add` guard (or when the assertion at
line 235 fires independently). Any application using `arrow-buffer` to iterate
bitmasks from attacker-controlled byte buffers can be crashed.

### Upstream duplicate status

**Related to #11691 but covers a distinct assertion path.** Issue #11691 and
PR #11700 primarily addressed the `PackedDecoder::read`/`PackedDecoder::skip` call
chain in `parquet`. The `BitChunks::new` constructor itself still panics on invalid
input — the fix in PR #11700 added validation in the `parquet` caller but did not
make `BitChunks::new` fallible. **This report frames the same call site as a
library-hardening concern:** `BitChunks::new` is a public API of `arrow-buffer` and
should not panic regardless of its arguments. Whether this is considered a separate
issue or a scope extension of #11691 is for the maintainers to decide.

### Unconfirmed: exact line number on `main`

The line numbers cited (234–235) are for tag 60.0.0. They should be confirmed
against the `main` branch before posting:
`gh api repos/apache/arrow-rs/contents/arrow-buffer/src/util/bit_chunk_iterator.rs?ref=main`.

---

## Duplicate-check table against apache/arrow-rs

For each of the four panics, we searched upstream issues on 2026-12-01 using
`gh search issues --repo apache/arrow-rs "<message fragment>"` and
`gh api search/issues?q=repo:apache/arrow-rs+<terms>`.

### Known closed malformed-file panics

| # | Title | State | Closed | Our message | Match? |
|---|---|---|---|---|---|
| [#9839](https://github.com/apache/arrow-rs/issues/9839) | Panic when reading malformed compact-Thrift bool fields in Parquet page metadata | closed | 2026-04-28 | `offset + len out of bounds` / `column start and length should not be negative` / `Decoder for dict should have been set` / `bit_chunk_iterator.rs:235` | **Different.** #9839 panics inside compact-Thrift parsing when a schema-declared bool field has a non-bool wire type. None of our panic messages overlap. |
| [#9992](https://github.com/apache/arrow-rs/issues/9992) | Record reader panics with "index out of bounds" when row group num_rows exceeds actual column data | closed | 2026-05-22 | same set | **Different.** #9992 panics in `TypedTripletIter::current_def_level` via `index out of bounds: the len is 0 but the index is N`. None of our panic messages overlap. |

### Our four panics vs. upstream

| # | Panic message | Upstream issue(s) | State | Verdict |
|---|---|---|---|---|
| 1 | `offset + len out of bounds` (definition levels) | [#11691](https://github.com/apache/arrow-rs/issues/11691) | closed (fixed in 60.2.0) | **Duplicate.** Already reported and fixed. |
| 2 | `column start and length should not be negative` | [#6255](https://github.com/apache/arrow-rs/issues/6255) | open (feature request) | **New (as a panic bug).** #6255 frames this as a feature request for validation; no bug-number tracks the panic itself as a defect. |
| 3 | `Decoder for dict should have been set` | [#12129](https://github.com/apache/arrow-rs/issues/12129) + related [#12498](https://github.com/apache/arrow-rs/issues/12498) | open | **Duplicate.** Already reported as #12129 (still open, no fix merged). |
| 4 | `bit_chunk_iterator.rs:235` assertion | Related to #11691 (same file, different assertion path) | see report | **New framing.** #11691's fix patched the `parquet` caller; `BitChunks::new` as a public `arrow-buffer` API still panics on invalid input. Whether this is a separate issue depends on maintainer judgement. |

**What we could not confirm.** Whether the `ByteArrayDecoderDictionary::skip` path
also calls `BitChunks::new` with unchecked parameters after PR #11700 is unconfirmed.
Searching for `BitChunks` calls across the `parquet` crate was done via code search
and found no additional call sites, but a maintainer should verify by reading all
callers of `UnalignedBitChunk::new` and `BitChunks::new` in the 60.2.0 source tree.

---

## Summary

| Report | Filed upstream? | Status | Owner action needed |
|---|---|---|---|
| 1 — `offset + len out of bounds` | Yes (#11691) | Fixed in 60.2.0 | Note the version range. No new filing needed. |
| 2 — `column start and length should not be negative` | No bug filed | Untracked as a panic | **File a new issue** referencing #6255. *(Superseded 2026-12-23: #6255 was closed by #12369, merged 2026-12-08 and not yet released. Nothing is left to file; see the re-check at the top.)* |
| 3 — `Decoder for dict should have been set` | Yes (#12129) | Open, unfixed | No new filing needed. Up-vote #12129. *(2026-12-23: #12129 was closed by #12189, merged 2026-12-13 and not yet released.)* |
| 4 — `bit_chunk_iterator.rs:235` | No separate bug | Library-hardening gap | **File a new issue** or comment on #11691 to reopen as a broader fix. |

File attachments for new issues: attach a one-byte-mutated `.parquet` file from the
WeftDB test harness (generated by running `parquet_mutation.rs` and extracting the
mutant at the failing offset). The exact offset and substitution can be found by
adding a `println!` for the failing index in the harness.

*Nothing in this document was compiled or run. All crate versions come from
`Cargo.lock`, all line numbers from `gh api` reads of the 60.0.0 tag, and all
upstream issue lookups from `gh search` / `gh api` on 2026-12-01. The mutation counts
quoted above are historical figures from the WeftDB Phase-12 ROB-9 runs, not measurements
taken while preparing this document: the 15-of-14,161 figure comes from the strict
ingest-decode census recorded in `DECISIONS.md`, and the 4,070 one-bit mutants posted to a
running server from the board note at `docs/roadmap-notes.md:367`. Those two runs used
different corpora, so their counts are not comparable.*