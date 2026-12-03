# NoSuchUpload after a retried completion: require content evidence (#205)

## Cause

`complete_upload_with_retry` (`ia-core/src/upload/multipart.rs:438`) treats a
`NoSuchUpload` answer on a retried completion as success when
`object_landed` (`multipart.rs:468-484`) returns true. `object_landed`
compares only the file name and, when known, the size against the item's
metadata (`f.name == key && f.size == Some(want)`). An older file of the same
name and size with other content passes that test. The upload is then
reported `Uploaded`, and `--delete-after-upload` (`multipart.rs:996`) deletes
the only copy of content that was never stored.

## Evidence the code uses today

Name and size from `GET /metadata/{identifier}`. The listed `md5` is read
into `ItemFile::md5` but not consulted. The public `complete_upload` passes no
size, so for its callers any file of that name counts.

## Evidence available without a write request

- **The md5 listed in the item metadata.** IA lists a hex md5 for every
  original file. Comparing it with the md5 of the local file is a comparison
  of content: an older file with other content has another md5.
- **The completion's ETag.** Not available: the answer in question is a
  `NoSuchUpload` error, which carries no ETag. A multipart object's S3 ETag
  is in any case a digest of the part digests, not the file's md5.
- **The listed `mtime` against the upload's start.** It says when a file was
  written, not what it holds, and depends on two clocks agreeing. A
  concurrent upload of other content under the same name also passes it.

## Choice

The listed md5 must equal the local file's md5, and the listed size must
equal the local size. The local md5 is computed from the file at that
point, which happens only on this rare path. A md5 the caller already holds
is not used: with `--checksums` it is a claim from the checksums file that
nothing on the multipart path checks (the part md5s come from the bytes
sent), and a stale claim could equal the older file's md5. An
older file with different content cannot pass, because its md5 differs. A
file whose md5 matches holds this content, which is what the caller needs to
know before reporting success or deleting the local copy.

## When the evidence cannot be obtained

Each of these is a reported failure with the original `NoSuchUpload` error,
and the local file is kept:

- the metadata request fails;
- the item lists no file of that name, or lists it without an md5;
- the listed md5 or size differs;
- the local file cannot be hashed;
- the caller gave no description of the content (the public
  `complete_upload`, which has only the part ETags).

The cost of a wrong failure is a re-upload; the cost of a wrong success is
lost data. A completion that did apply may also be reported as failed when
IA has not yet updated the item metadata (the completion is applied by a
queued task); that is the conservative side, and a re-run of the upload
finds the stored file by md5 and skips it.

## Assumed server behaviour, not checked against the live endpoint

- IA's metadata lists the stored file's md5 as lowercase hex in `md5`, and
  that value is the md5 of the whole object for a file stored by a
  multipart completion.
- The metadata listing can lag the completion.

## Tests (ia-core/tests/upload_multipart.rs)

- An older same-size file with another md5: failure, local file kept.
- The listed md5 equals the local file's: success (the existing test).
- The same, with and without caller hashes: success.
- A `--checksums` md5 equal to the older file's, local content different:
  failure, local file kept.
- The metadata request fails: failure, local file kept.
- The listed file has no md5: failure, local file kept.
- The public `complete_upload`, NoSuchUpload after a retry: an error.
