---
description:
  Check which S3 requests, conditional writes, multipart operations, and access
  controls mikrio supports.
---

# S3 compatibility

Use `Store` for local buckets and [`S3Store`](api.md#embedded-s3) for an
existing AWS S3 bucket. Both listeners accept Signature Version 4 requests with
path-style addressing. Configure the endpoint, region, and credentials together.
SDKs and transfer helpers can require additional operations.

## S3 store

`S3Store`, its embedded SDK clients, and its loopback listener support the
following operations on the current objects in one regional bucket.

- **Buckets and listings** include HeadBucket and ListObjectsV2 with prefixes,
  delimiters, and pagination.
- **Reads** include HeadObject and GetObject with a single byte range, read
  conditions, and checksum mode.
- **Writes** include PutObject with metadata, checksums, `If-Match`, and
  `If-None-Match`, and DeleteObject with `If-Match`.
- **Multipart uploads** include CreateMultipartUpload, UploadPart, ListParts,
  ListMultipartUploads, CompleteMultipartUpload, and AbortMultipartUpload.

Online `WriteThrough` sends writes to S3. A pending
[delivery](api.md#explicit-delivery) reserves its key against PUT, DELETE, and
multipart completion through that directory. Conflicts return HTTP 409
(`OperationAborted`). An active write also prevents a new delivery for its key.

In [write-back mode](api.md#write-back-and-offline-access), PUT and multipart
completion accept new objects locally. Upload IDs, parts, and upload listings
belong to the directory. DELETE and write conditions are unsupported. GET, HEAD,
and LIST include pending objects. Each online object listing requires an
authorized S3 response.

Offline reads and listings use local data only. Keep pagination tokens within
the original directory, view, and filters. HeadBucket, pin refresh, worker
startup, and write-through mutations require an online connection. Offline
responses include `x-mikrio-offline: true`. A missing local copy returns HTTP
503 (`ServiceUnavailable`).

Cacheable responses use S3 Standard and SSE-S3. They need a non-null version ID
or a single-part ETag with 32 hexadecimal digits. Responses with
`Cache-Control: no-store`, composite checksums, or multiple checksums bypass the
cache. A single cached response can hold up to 5 GiB, subject to
[available space](storage.md#s3-directories).

Use a direct S3 client for version selection, copy, batch deletes, tagging,
part-number reads, response overrides, Requester Pays, explicit encryption
options, presigned URLs, and bucket administration.

The [SDK checks](building.md#embedded-s3) use a local test server. Verify access
and encryption settings against your own bucket.

## Operations

The remaining sections describe the local `Store`.

- **Buckets:** CreateBucket, ListBuckets, HeadBucket, DeleteBucket,
  GetBucketLocation.
- **Objects:** PutObject, GetObject, HeadObject, DeleteObject, DeleteObjects,
  CopyObject, ListObjectsV2.
- **Multipart:** CreateMultipartUpload, UploadPart, UploadPartCopy, ListParts,
  ListMultipartUploads, CompleteMultipartUpload, AbortMultipartUpload.
- **Object attributes:** GetObjectAttributes.
- **Object tags:** PutObjectTagging, GetObjectTagging, DeleteObjectTagging.
- **CORS:** PutBucketCors, GetBucketCors, DeleteBucketCors.
- **Lifecycle:** PutBucketLifecycleConfiguration,
  GetBucketLifecycleConfiguration, DeleteBucketLifecycle.
- **Bucket policies:** PutBucketPolicy, GetBucketPolicy, DeleteBucketPolicy,
  GetBucketPolicyStatus.
- **Public access:** PutPublicAccessBlock, GetPublicAccessBlock,
  DeletePublicAccessBlock.
- **Ownership:** PutBucketOwnershipControls, GetBucketOwnershipControls,
  GetBucketAcl, GetObjectAcl.
- **Signed forms:** PostObject (HTTP only).

The local `Store` provides 40 native storage operations and 12
[administration methods](api.md#access-administration). Signed form POST uses
the existing PUT worker. Transfer helpers and high-level AWS CLI commands can
issue requests outside this subset.

## Object behavior

PUT replaces the current object unless a supported condition prevents it.
Destination `If-Match` and `If-None-Match` apply atomically. DELETE supports an
ETag condition; unconditional deletion of an absent key in an existing bucket
succeeds. Batch deletion reports each input position independently.

The HTTP listener returns `501 NotImplemented` for `If-Modified-Since` or
`If-Unmodified-Since` on object writes and deletes, including multipart writes
and aborts. These headers apply to GET and HEAD. COPY uses
`x-amz-copy-source-if-modified-since` and
`x-amz-copy-source-if-unmodified-since` for source date conditions.

GET and HEAD support read conditions, a single byte range, completed-object part
selection, checksum mode, expected-owner assertions, and the six signed response
overrides. HEAD never returns a body. Range and part selection are distinct
requests; unsupported combinations are rejected. Body metadata belongs to the
selected generation, including while another writer replaces the key.

COPY supports source read conditions, destination write conditions, and COPY or
REPLACE metadata/tag directives. Part copy reads an existing local object with
optional closed-range selection. A copy source is not an arbitrary URL to fetch.
Clients must inspect the complete response, including embedded errors.

Multipart initiation persists an upload without publishing an object. Parts are
durable, replaceable by part number, and independently validated. Completion
publishes the selected ordered parts as one object. Failed conditions, changed
parts, abort, and competing completion are handled at the publication boundary.
GetObjectAttributes reports selected metadata and completed-part groups.

Supported integrity fields include Content-MD5 and flexible CRC32, CRC32C,
CRC64NVME, SHA1, and SHA256 checksums subject to the operation's full-object or
composite rules. ETags are protocol values, not universal full-object hashes or
unique mutation identifiers. Ordinary reads do not rehash every stored payload.

## Listings, tags, and retention

ListObjectsV2 supports prefixes, delimiters, start-after, bounded pages, and
continuation tokens. Ordering is bytewise. Tokens are scoped to their store,
bucket, and filter; listings across pages are live views, not a frozen snapshot.
ListBuckets and multipart listings have their own pagination fields.

Tag replacement is atomic for the current object and has separate permissions
from reading or writing its body. Tags are case-sensitive, replace the whole
set, and do not change the payload ETag. Tag writes do not support If-Match
conditions; applications must coordinate them with object replacement and their
own state.

Tag keys beginning with any ASCII case variant of `aws:` are reserved. This rule
applies to stored tags as well as new requests. Tag values preserve case and may
contain that prefix.

Lifecycle supports Enabled/Disabled prefix rules with expiration days,
incomplete-multipart abort days, or both. It does not support arbitrary S3
filters, storage-class transitions, or versioned-object actions. Reopening a
store resumes retention using original ages.

For each action, mikrio uses the shortest duration among matching enabled rules.
It adds that number of 24-hour days to the stored object age anchor or upload
initiation time, then selects the first UTC midnight strictly after that
instant. Bounded maintenance and active readers can delay cleanup past that
deadline. Changing a rule does not reset the object's or upload's age.

## Access and browsers

New buckets block public access. Identity policies and bucket policies use the
supported local policy language; unsupported actions, operators, and conditions
are rejected atomically. Removing Block Public Access does not itself grant
access. Policy status describes whether a policy is public, not whether other
controls permit a particular request.

Ownership is BucketOwnerEnforced. ACL reads return owner-only representations;
mutable ACL authorization and other ownership modes are unsupported. Invalid
supplied authentication never falls back to anonymous access.

CORS controls browser access to responses and preflight handling; it grants no
S3 permission. Preflights check bucket CORS rules independently of URL
signatures; the actual storage request still requires authorization. Use
explicit trusted HTTPS origins and a reverse proxy that preserves signed request
components.

Signed multipart/form-data POST supports SigV4 policy conditions, bounded file
streaming, supported metadata/tags/checksums, and success status or redirect
responses. It performs unconditional replacement. A signed policy does not
reserve the key or prevent reuse; applications reconcile late uploads and lost
responses. The [attachment example](../examples/node/attachments/README.md)
shows a permanent-key workflow.

## Unsupported features

- Versioning, object lock, retention legal holds, replication, and event
  delivery.
- Engine-managed encryption at rest, SSE-S3, SSE-KMS, and SSE-C.
- ListObjects V1, bucket tagging, object annotations, and additional bucket
  APIs.
- Mutable ACLs, cross-account delegation, IAM provisioning, roles, and STS
  tokens.
- Virtual-hosted bucket addressing and directory buckets.

Recognized unsupported semantics fail explicitly rather than being silently
accepted. Native filesystem access remains administrative authority, outside the
HTTP policy boundary.
