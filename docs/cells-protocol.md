# Pydio Cells protocol reference

Everything the Rust client needs to know to talk to a Pydio Cells server. The facts were read from the
`pydio/cells` source at tag `v5.0.3` and from the legacy Go client in this repository (last Go commit:
`6fae51e`). Paths in brackets point to the upstream file that proves a statement.

This document is the only thing carried over from the legacy client. Do not port its sync logic.

## 1. Channels

| Purpose | Transport | Address |
|---|---|---|
| Discovery, search, recycle-bin delete, server title | REST (JSON over HTTPS) | `{server}/a/...` |
| Login and tokens | OpenID Connect | `{server}/oidc/...` |
| List, stat, mkdir, move, change events | gRPC | `{host}:{grpc port}` |
| File content up and down | S3 (Signature V4) | `{server}/data/{key}` |

`{server}` is the normalized base URL: scheme, host and optional port, no trailing slash.

## 2. Pitfalls that fail silently

Read these before writing code. Each one compiles and then misbehaves.

1. **The user agent decides which workspaces exist.** Every gRPC call must carry the metadata
   `x-pydio-grpc-user-agent: cells-sync/1.0.0`. The server strips the prefix `cells-sync/`, parses the rest as a
   version and expects a version greater than `0.9.2`. Any other name, or `cells-sync/0.1.0`, makes `ListNodes`
   on the root return **no workspaces**, and listing inside a workspace fails with `FAILED_PRECONDITION`.
   This value is a protocol constant. It is not our product version. [`gateway/grpc/handler.go`]
2. **The gRPC `Etag` is not an MD5 of the file.** It is the Cells block hash (section 6).
3. **`Etag == "temporary"`** means the server is still indexing the file. Never store it. Poll `ReadNode`.
4. **gRPC `DeleteNode` is a permanent delete.** Use REST `/a/tree/delete` so files go to the recycle bin.
5. **`StreamChanges` has no cursor.** Events that happen while disconnected are lost. Every (re)connect needs
   a full listing (section 5.3).
6. **`MetaStore` values are JSON-encoded strings.** The label `Marketing` arrives as `"Marketing"` including the
   quotes; a flag may arrive as `true` or as `"true"`. Decode with `serde_json` and accept both flag forms.
7. **`X-Pydio-Bearer` is rejected by the S3 gateway** in v5. The token is the S3 access key instead (section 7).
8. **Multipart part size must be a multiple of 10 MiB** (except the last part), otherwise the server computes a
   different block hash than the client.
9. **OAuth redirect URIs are fixed on the server.** Only `http://localhost:[3636-3666]/servers/callback` works.
   `127.0.0.1` in the URI is refused.
10. **Server `MTime` is the upload time.** Never compare a local mtime with a remote mtime to detect changes.

## 3. Discovery

`GET {server}/a/config/discovery`, no authentication. Relevant part of the answer:

```json
{ "Endpoints": { "grpc": "33060" } }
```

- `Endpoints.grpc` may hold a comma-separated list; take the first entry.
- If it is missing, use the port of `{server}` (443 for https, 80 for http).
- The gRPC host is always the host of `{server}`. TLS is used if and only if `{server}` is https. For http use h2c.

`GET {server}/a/frontend/bootconf`, no authentication. `customWording.title` is the display name of the server.
Fall back to the host name when it is empty or the request fails.

### Self-signed certificates

Cells installations on a LAN often use a self-signed certificate. Never disable verification globally. On an
untrusted certificate the client reports the SHA-256 fingerprint of the leaf certificate, the user confirms it, and
from then on only this exact certificate is accepted for this account. REST, OIDC, S3 and gRPC must all use the same
`rustls::ClientConfig`.

## 4. Login

Authorization code flow with PKCE (S256), public client, no secret.

| Item | Value |
|---|---|
| Client id | `cells-sync` |
| Scope | `openid email profile pydio offline` |
| Metadata | `{server}/oidc/.well-known/openid-configuration` |
| Token endpoint | `{server}/oidc/oauth2/token` |
| Redirect URI | `http://localhost:{port}/servers/callback`, port 3636 to 3666 |

Flow: bind the first free port in the range on both `127.0.0.1` and `[::1]` (the browser may resolve `localhost` to
either), open the authorization URL in the default browser, accept exactly one callback whose `state` matches, answer
with a small static page, exchange the code, close the listener. Give up after five minutes.

Token response fields: `access_token`, `id_token`, `refresh_token`, `expires_in` (seconds).

- The **access token** authenticates gRPC, REST and S3.
- Read the login name from the `name` claim of the id token. The signature need not be verified because the token came
  straight from the token endpoint over TLS. Discard the id token afterwards.
- Refresh with a form POST: `grant_type=refresh_token`, `client_id=cells-sync`, `refresh_token`, `scope`.
- **Refresh tokens rotate.** Persist the new refresh token before using the new access token. Allow only one refresh at
  a time per account.
- HTTP 400 or 401 from the token endpoint means the session is gone: state `AuthRequired`. A network error is not a
  logout: keep the token and retry.

## 5. Tree over gRPC

Every call carries this metadata:

```text
x-pydio-bearer: <access token>
x-pydio-grpc-user-agent: cells-sync/1.0.0
x-pydio-client-uuid: <uuid, constant per installation>
```

### 5.1 Minimal proto

Save as `proto/cells-tree.proto`. Field numbers are part of the wire format; do not change them. Unknown fields sent by
newer servers are ignored.

```proto
syntax = "proto3";
package tree;

service NodeProvider {
  rpc ReadNode(ReadNodeRequest) returns (ReadNodeResponse);
  rpc ListNodes(ListNodesRequest) returns (stream ListNodesResponse);
}
service NodeReceiver {
  rpc CreateNode(CreateNodeRequest) returns (CreateNodeResponse);
  rpc UpdateNode(UpdateNodeRequest) returns (UpdateNodeResponse);
}
service NodeChangesStreamer {
  rpc StreamChanges(StreamChangesRequest) returns (stream NodeChangeEvent);
}

enum NodeType { UNKNOWN = 0; LEAF = 1; COLLECTION = 2; }

message Node {
  string Uuid = 1;
  string Path = 2;
  NodeType Type = 3;
  int64 Size = 4;
  int64 MTime = 5;
  int32 Mode = 6;
  string Etag = 7;
  map<string, string> MetaStore = 8;
}

message ReadNodeRequest { Node Node = 1; bool WithExtendedStats = 3; }
message ReadNodeResponse { bool Success = 1; Node Node = 2; }
message ListNodesRequest { Node Node = 1; bool Recursive = 2; int64 Limit = 4; int64 Offset = 5; }
message ListNodesResponse { Node Node = 1; }
message CreateNodeRequest { Node Node = 1; bool UpdateIfExists = 2; }
message CreateNodeResponse { bool Success = 1; Node Node = 2; }
message UpdateNodeRequest { Node From = 1; Node To = 2; }
message UpdateNodeResponse { bool Success = 1; Node Node = 2; }
message StreamChangesRequest { string RootPath = 1; }
message NodeChangeEvent {
  enum EventType {
    CREATE = 0; READ = 1; UPDATE_PATH = 2; UPDATE_CONTENT = 3;
    UPDATE_META = 4; DELETE = 5; UPDATE_USER_META = 6;
  }
  EventType Type = 1;
  Node Source = 2;
  Node Target = 3;
  map<string, string> Metadata = 6;
}
```

`protoc` is not required: compile with `protox` in `build.rs` and pass the descriptor set to `tonic-prost-build`.

### 5.2 Paths and calls

A server path is `{workspace slug}/{relative path}`, separated by `/`, without a leading slash.

| Need | Call |
|---|---|
| List workspaces | `ListNodes { Node.Path: "", Recursive: false }` |
| List everything in a workspace | `ListNodes { Node.Path: slug, Recursive: true }` |
| Stat | `ReadNode { Node.Path }`; gRPC code `NOT_FOUND` when missing |
| Size and file count of a workspace | `ReadNode { Node.Path: slug, WithExtendedStats: true }`, then `RecursiveChildrenSize` and `RecursiveChildrenFiles` in `MetaStore` |
| Create folder | `CreateNode { Node { Path, Type: COLLECTION } }`, uuid empty |
| Rename or move | `UpdateNode { From: node from ReadNode, To: same node with new Path }`; timeout five minutes |

After creating or moving a **folder**, poll `ReadNode` on the new path (every second, up to ten seconds) before using
it as a parent. Indexing is asynchronous.

Workspace nodes carry this metadata: `ws_uuid`, `ws_slug`, `ws_label`, `ws_scope`, `ws_syncable`, `ws_permissions`.

- A root entry with a non-empty `ws_scope` is a workspace. Offer it only if `ws_syncable` is true. An administrator has
  to allow synchronization per workspace.
- `node_readonly` or `level_readonly` being true means uploads are refused.

Skip these entries in every listing: any node named `.pydio`; the folder `recycle_bin` directly below the workspace
root including everything inside. A file with `Etag == "temporary"` exists but must not be stored yet (re-read it
later); never treat it as missing.

### 5.3 Change events

Open one stream per workspace with `RootPath = slug`. Connect in this order so nothing gets lost:

1. Open the stream and buffer incoming events.
2. List the workspace recursively and compare the result with the local database.
3. Process the buffered events, then continue live.
4. When the stream ends for any reason, wait (5 s, doubling up to 5 min) and start again at 1.

Two properties of the Go server matter for the client:

- The response headers of `StreamChanges` arrive only with the first event. Do not wait for them before listing.
- Do not send HTTP/2 pings more often than every five minutes. The default enforcement policy closes such
  connections (`too_many_pings`), which would hit every idle change stream.

Treat an event only as a hint that a path changed. Call `ReadNode` for the current state instead of trusting the `Etag`
or `Size` inside the event. This makes duplicates, reordering and echoes of our own changes harmless. `UPDATE_PATH`
carries the old path in `Source` and the new one in `Target`. Ignore `READ`, `UPDATE_META` and `UPDATE_USER_META`.

**A listing that ended with an error is not a listing.** Never derive deletions from an incomplete one.

## 6. Cells block hash

Hashing version `v4`. Lowercase hex. [`common/utils/hasher/block-hash.go`]

```text
blocks = content split into chunks of 10 MiB (10 * 1024 * 1024 bytes)
         the last chunk may be shorter; empty content is one empty chunk
hash   = hex(md5( md5(blocks[0]) || md5(blocks[1]) || ... ))     inner digests as raw 16 bytes
```

The outer MD5 is applied even when there is only one block. Test vectors:

| Content | Hash |
|---|---|
| empty | `59adb24ef3cdbe0297f05b395827453f` |
| `hello` (5 bytes) | `62109206880d38a4010a98e11243924a` |
| 10485759 zero bytes | `a1c9606db496a66992ef8e38aea8fde1` |
| 10485760 zero bytes | `9fbaeee0ccc66f9a8e3d3641dca37281` |
| 10485761 zero bytes | `6cd9bc72037834a89584556663e1e232` |
| 26214400 zero bytes | `2ce8f356eec49e7cac7ea90b20f5b793` |

If a node's `Etag` contains `-` or is not 32 hex characters, the server has no block hash for it. Treat the hash as
unknown, compare size only, and compute the hash after downloading.

## 7. File content over S3

| Item | Value |
|---|---|
| URL | path style: `{server}/data/{slug}/{relative path}` |
| Region / service | `us-east-1` / `s3` |
| Access key | the current access token |
| Secret key | `gatewaysecret` (public upstream constant, not a secret of ours) |
| Payload hash | `UNSIGNED-PAYLOAD` |
| Extra header | `X-Pydio-Client-Uuid` |

Percent-encode every path segment once (UTF-8, `/` stays). Sign each request right before sending it, with a token that
stays valid for at least 60 more seconds.

- **Download:** `GET`, with `Range: bytes=a-b` for partial content; expect 206.
- **Upload up to 50 MiB:** one `PUT` with `Content-Length`. Empty files are allowed.
- **Larger uploads:** multipart. `POST ?uploads`, then `PUT ?partNumber=n&uploadId=id` (keep the `ETag` response
  header of every part), then `POST ?uploadId=id` with the XML part list. On abandonment `DELETE ?uploadId=id`.
  Part size is 50 MiB; if that would need more than 8000 parts, the smallest multiple of 10 MiB that does not.
- Sign every part with the current token, so an upload may outlive a token.
- `CompleteMultipartUpload` can answer 200 with an `<Error>` body. Parse the body before reporting success.
- The server caches part hashes for 48 hours. If completion fails or the upload id is unknown, abort and start over.
- After an upload poll `ReadNode` every 500 ms, up to 30 s, until `Etag` is neither empty nor `temporary`. It must equal
  the local block hash.

The S3 `ETag` header is the storage tag, not the block hash. Do not compare the two.

## 8. REST

Header `Authorization: Bearer <access token>`. Field names are case-sensitive. 64-bit integers may arrive as JSON
strings; accept both. All fields may be absent.

**Delete to recycle bin:** `POST {server}/a/tree/delete`

```json
{ "Nodes": [ { "Path": "marketing/old.pdf" } ], "Recursive": true, "RemovePermanently": false }
```

The answer lists background jobs. The delete is finished when `ReadNode` returns `NOT_FOUND`; poll up to 60 s. A path
that is already gone counts as success.

**Search:** `POST {server}/a/search/nodes`

```json
{ "Query": { "FileName": "konzept", "PathPrefix": ["marketing", "personal-files"] }, "Size": 50, "From": 0 }
```

Answer: `{ "Results": [Node], "Total": n }`, with node fields as in the proto.

## 9. Error mapping

| Signal | Client error |
|---|---|
| connection refused, DNS, timeout, gRPC `UNAVAILABLE`, HTTP 502/503/504 | `Offline`, retry |
| untrusted certificate | `UntrustedCertificate { fingerprint }` |
| HTTP 401, gRPC `UNAUTHENTICATED` | refresh once and repeat, then `AuthRequired` |
| HTTP 403, gRPC `PERMISSION_DENIED` | `Forbidden` |
| HTTP 404, gRPC `NOT_FOUND` | `NotFound` |
| HTTP 409, gRPC `ALREADY_EXISTS` | `AlreadyExists` |
| HTTP 423 | `Locked`, retry |
| gRPC `FAILED_PRECONDITION` with "hashing formats differ" | `UnsupportedHashing`, an administrator must rehash the datasource |
| HTTP 507, or a quota message in the answer | `QuotaExceeded` |
| anything else | `Server { code, message }` |
