# mcp-fs

Rust-based MCP server for filesystem access.

## Build

```bash
cargo build
```

## Build the browser UI

```bash
cd frontend
npm install
npm run build
```

## Run

```bash
cargo run -- --root "/path/to/project"
```

## Startup options

- `--root <path>`: configure the default root (default: CWD)
- `--allow-root <path>`: allow access to additional roots (repeatable). Relative paths are resolved from the working directory
- `--allow-escape`: allow paths outside the configured roots
- `--config <path>`: JSON config file to override env/defaults
- `--print-config-schema`: print the configuration schema and exit
- `--find-limit <n>`: default limit for `find_files` (default: 200). Use `0` for unlimited
- `--search-max-bytes <n>`: maximum output size for `search_files` responses (default: 51200). Use `0` for unlimited
- `--search-summary-top <n>`: when summary output is still too large, return top N files by match count (default: 20). Use `0` for unlimited
- `--read-max-bytes <n>`: maximum total output bytes for `read_file` (default: 51200). Use `0` for unlimited
- `--read-max-line-bytes <n>`: maximum bytes per line for `read_file` before truncation (default: 25600). Use `0` for unlimited
- `--image-max-bytes <n>`: maximum raw bytes per image for `read_file` and `read_multiple_files` (default: 4194304, 4 MiB)
- `--image-batch-max-bytes <n>`: maximum aggregate raw image bytes per `read_multiple_files` call (default: 12582912, 12 MiB)
- `--audio-max-bytes <n>` / `--audio-batch-max-bytes <n>`: raw audio bytes per file / aggregate per batch (defaults: 8388608 / 25165824)
- `--video-max-bytes <n>` / `--video-batch-max-bytes <n>`: raw video bytes per file / aggregate per batch (defaults: 16777216 / 33554432)
- `--pdf-max-bytes <n>` / `--pdf-batch-max-bytes <n>`: raw PDF bytes per file / aggregate per batch (defaults: 8388608 / 25165824)
- `--enable-binary-read-tools <bool>`: expose `read_file_binary` and `read_multiple_files_binary` in `tools/list` (default: false)
- `--review-on-apply <bool>`: generate review artifacts for non-preview edit/write calls (default: true)
- `--preview-uris-in-content <bool>`: include preview URIs in tool `content` instead of response `_meta` (default: false)
- `--otel-enabled <bool>`: enable OpenTelemetry tracing (default: true)
- `--otel-endpoint <url>`: OTLP endpoint (default: http://127.0.0.1:4317)
- `--otel-service-name <name>`: OTEL service.name (default: mcp-fs)

Environment variables:

- `MCP_ROOT`: same as `--root`
- `MCP_ALLOWED_ROOTS`: comma-separated list of additional allowed roots
- `POLYMR_FILE_ROOTS`: optional Polymr workspace roots as a UTF-8 JSON array (see below)
- `MCP_ALLOW_ESCAPE`: `1|true|yes` to allow escape
- `MCP_CONFIG`: JSON config file to override env/defaults
- `MCP_FIND_LIMIT`: same as `--find-limit`
- `MCP_SEARCH_MAX_BYTES`: same as `--search-max-bytes`
- `MCP_SEARCH_SUMMARY_TOP`: same as `--search-summary-top`
- `MCP_READ_MAX_BYTES`: same as `--read-max-bytes`
- `MCP_READ_MAX_LINE_BYTES`: same as `--read-max-line-bytes`
- `MCP_IMAGE_MAX_BYTES`: same as `--image-max-bytes`
- `MCP_IMAGE_BATCH_MAX_BYTES`: same as `--image-batch-max-bytes`
- `MCP_AUDIO_MAX_BYTES` / `MCP_AUDIO_BATCH_MAX_BYTES`: same as audio CLI options
- `MCP_VIDEO_MAX_BYTES` / `MCP_VIDEO_BATCH_MAX_BYTES`: same as video CLI options
- `MCP_PDF_MAX_BYTES` / `MCP_PDF_BATCH_MAX_BYTES`: same as PDF CLI options
- `MCP_ENABLE_BINARY_READ_TOOLS`: same as `--enable-binary-read-tools`
- `MCP_REVIEW_ON_APPLY`: same as `--review-on-apply`
- `MCP_PREVIEW_URIS_IN_CONTENT`: same as `--preview-uris-in-content`
- `MCP_OTEL_ENABLED`: same as `--otel-enabled`
- `MCP_OTEL_ENDPOINT`: same as `--otel-endpoint`
- `MCP_OTEL_SERVICE_NAME`: same as `--otel-service-name`

## Configuration

Configuration sources are merged in this order (see SEP-1596 for config schema behavior):

1. Environment/CLI defaults
2. `--config` / `MCP_CONFIG` JSON
3. `initialize` params via `capabilities.experimental.configuration`
4. Per-call `_meta.policy` overrides and restrictions

When a JSON config or `initialize` configuration supplies `roots`, it replaces the previous server-configured list, not the inherited Polymr roots. If the list is empty or no entry has `default: true`, relative paths use the server's startup working directory. Other roots remain available by absolute path.

When set, `POLYMR_FILE_ROOTS` must be a UTF-8 JSON array of objects with exactly two fields: `path` (an absolute path to an existing directory) and `primary` (a boolean). Exactly one entry must have `primary: true`, including when the array contains just one root. For example:

```json
[{"path":"/workspace/main","primary":true},{"path":"/workspace/shared files, notes","primary":false}]
```

All entries, including the primary, are added to the effective roots. Canonical duplicates are listed once; server-configured settings win over inherited entries, and inherited children do not bypass their most specific configured ancestor's restrictions. `primary` is metadata only: it neither changes the process working directory nor selects the default root. Polymr normally starts the process in the main workspace directory, but an explicitly configured default still takes precedence. Invalid supplied values fail startup. If the variable is unset, root handling and `MCP_ALLOWED_ROOTS` are unchanged.

The configuration schema is available in the initialize response (`configSchema`) and via `--print-config-schema`.
JSON config and initialize configuration use `image_max_bytes`, `image_batch_max_bytes`, `audio_max_bytes`, `audio_batch_max_bytes`, `video_max_bytes`, `video_batch_max_bytes`, `pdf_max_bytes`, and `pdf_batch_max_bytes` (positive integer raw byte counts). Unlike text read limits, `0` and `null` are invalid; none can disable the cap or be overridden by per-call policy. Each media batch cap applies only to its own type, independently of text byte limits.
Initialize capabilities include `capabilities.experimental.policy.enabled = true` to indicate policy support. `allow_local_http_urls` is a boolean checkbox in `configSchema` (`scope: "any"`, default `false`), available in JSON config, initialize configuration, and per-call policy. The [download limits](#download-files) are available through the same three sources.

Custom schema metadata:

- `scope`: `configuration`, `policy`, or `any` (default). Marks whether a field is only valid at configuration time, only valid in `_meta.policy`, or valid in both.
- `audience`: `human`, `llm`, or `any` (default). Indicates whether a field is intended for a human operator, an LLM policy layer, or both.

Example initialize payload:

```json
{
	"method": "initialize",
	"params": {
		"capabilities": {
			"experimental": {
				"configuration": {
					"roots": [
						{
							"path": "/home/alex",
							"default": true,
							"deny": [
								"**/.git/**"
							],
							"allow": [
								"test/**"
							]
						}
					]
				}
			}
		}
	}
}
```

Root fields:

- `path`: root path (absolute or working-directory-relative)
- `default`: true for the default root used by relative paths (if multiple defaults are set, the first is used and the rest are cleared)
- `immutable`: glob patterns that disallow write/edit/move/delete (empty means all paths are mutable; use `"**"` to freeze everything)
- `deny`: glob patterns to exclude from all operations
- `allow`: glob patterns to include (anything else is denied)

## Tools

The server exposes tools via `tools/list` and `tools/call`:

- `find_files`: fd-compatible file finder
- `search_files`: ripgrep-based text search
- `read_file`: read text with start_line/limit, or signature-detected PNG/JPEG/GIF/WebP, ID3 MP3/Ogg Opus or Vorbis/FLAC/WAV, MP4 (isom/iso2/mp41/mp42/avc1), or PDF 1.x under per-file caps
- `read_file_binary`: read file bytes as base64 with offset/limit (disabled by default; enable with `--enable-binary-read-tools`)
- `read_multiple_files_binary`: read multiple files as base64 with per-file offset/limit and caps (disabled by default; enable with `--enable-binary-read-tools`)
- `read_multiple_files`: read multiple text/image/audio/video/PDF files in original order with separate per-file and per-type batch caps
- `download_file`: save an HTTP(S) response to an existing writable directory without replacing files
- `write_file`: write changes (mode: `overwrite|append|prepend`)
- `edit_file`: replace exact matches in a file
- `list_roots`: list configured roots and per-call read grants
- `move_file`: move/rename a file or directory (fails if destination exists)
- `delete_file`: delete files or directories recursively via `paths`

Binary formats are identified from headers, not filenames; unsupported or corrupt binary files return an error. This initial set does not decode or fully validate audio/video/PDF containers. SVG remains text. Explicit `start_line` or `limit` is rejected for recognized binary media. Each successful binary entry has `type`, `mimeType`, `bytes_read`, and base64 `content` in structuredContent (in `files[]` for batches); text defaults to `type: text`, `mimeType: text/plain` and retains line fields. MCP content uses `{type:image,data,mimeType}` for images, `{type:audio,data,mimeType}` for audio, and `{type:resource,resource:{uri,mimeType,blob}}` for MP4/PDF. Resource `uri` is a percent-escaped absolute file URI also present in structuredContent; it identifies the source, not a new read endpoint. A short text block attributes each binary block to its source without repeating base64. Batch errors remain per-file.

Use `tools/list` to get full input/output schemas.

Notes:

- Preview mode for `edit_file` is enabled via `_meta.preview` inside `tools/call` params.
- `tools/list` includes `annotations.preview: true` for tools that support preview.
- Filesystem read/write tools accept `_meta.allowed_scopes` to allow per-call access to additional roots (string or array); `download_file` stays within configured roots.
- `find_files` and `search_files` skip hidden paths by default; set `include_hidden` (config, policy, or per-call) to include them.
- Binary read tools are implemented but not exposed by default because most model clients cannot reliably consume opaque binary data (e.g. Excel). Enable them with `--enable-binary-read-tools` if needed. We may re-enable/expand for images/audio/video when model support improves.

### Download files

`download_file` takes `url`, `destination_dir`, and optional `filename` and `headers`. `destination_dir` is relative to the default root or absolute inside a configured root; it must already exist. Traversal and symlinked destination components are rejected. The call does not support preview, `allow_escape`, or grants to additional roots. Directory and final filename must pass the applicable deny, allow, immutable, blocked-root, and filesystem write-denial controls. The static `download:file` annotation is for clients; the server does not check grants for it.

```json
{
	"name": "download_file",
	"arguments": { "url": "http://127.0.0.1:8080/report.pdf", "destination_dir": "." },
	"_meta": { "policy": { "allow_local_http_urls": true } }
}
```

The policy boolean overrides configuration in either direction for this call only. Omit it to inherit the configured value. With it off, every hop requires a public IP; all DNS answers must pass that check and only those answers can be dialed. With it on, HTTP(S) can reach internal or loopback services. `file://`, URL userinfo, HTTPS downgrades, and implicit proxies are never allowed. TLS uses the bundled public roots.

`headers` is a string map. Accepted headers include `Accept`, `Accept-Language`, `Accept-Encoding`, `Cache-Control`, `Pragma`, `User-Agent`, and `X-*` headers other than routing or method-override families. `Authorization`, `Cookie`, and custom headers with credential-like names require HTTPS. Do not put credentials in cleartext URLs or other headers. All caller-supplied headers are dropped on cross-origin redirects, with no automatic referrer or cookies. Requests use GET, with a fixed 5-second connect timeout and a fixed 10-second read timeout. No automatic decompression is performed.

| Configuration / policy key | Default | Meaning |
| --- | ---: | --- |
| `download_max_bytes` | `67108864` (64 MiB) | Maximum raw final-response body bytes. Oversized declared lengths are rejected early, and streamed bytes are counted even without `Content-Length`. |
| `download_timeout_seconds` | `60` | Total deadline in whole seconds, from before the first request (including DNS) through redirects and body streaming. It does not reset between hops or chunks. The fixed connect and read timeouts still apply. |
| `download_max_redirects` | `5` | Maximum number of redirects followed, not counting the initial request. `0` allows only a direct response. |

These keys accept JSON integers only. Bytes must be positive, redirects non-negative, both at most `18446744073709551615`; timeout must be between `1` and `4294967295` seconds. Zero never disables a limit. Per-call `_meta.policy` values replace the corresponding configured values for that call only and may increase or decrease them. Omitted keys inherit configuration. These keys are not tool arguments.

An explicit filename must be a safe single name. Otherwise, the percent-decoded basename of the final URL is used if safe, or `unnamed`. `Content-Disposition` does not choose a filename. Staging uses an exclusive directory under the destination; successful transfers are published by a same-filesystem hard link (the destination filesystem must support it). Collisions use `report (1).pdf`, `report (2).pdf`, and so on, without overwriting existing entries. Successful results contain absolute `path`, `filename`, `bytes_written`, and the reported `content_type` when present as text. Failed transfers clean up staging; abrupt process termination can leave a staging directory. Configured root trees should not be writable or movable by untrusted local OS principals; handle-relative operations prevent symlink redirection but are not a sandbox against principals that can move already-open directories or alter mounts.

### Runtime Policy

Calls can restrict access further with `_meta.policy`. Policy roots must match configured roots by `path`.
Filesystem policy can only restrict, never expand. Download network and transfer settings are independent per-call overrides.
Policy cannot redefine roots or change the default root; tool results are relative to configured roots and must remain stable.
Use `allow`/`deny` globs (and `immutable`) to narrow access instead.
Policy may set `blocked: true` for a root, but the default root cannot be blocked.

Example:

```json
{
	"_meta": {
		"policy": {
			"roots": [
				{
					"path": "/home/alex",
					"blocked": false,
					"allow": [
						"test/**"
					],
					"deny": [
						"**/secrets/**"
					],
					"immutable": [
						"**/*.lock"
					]
				}
			]
		}
	}
}
```

When a policy is present:

- any root with `blocked: true` is excluded entirely
- allow/deny apply to all filesystem operations, including downloads
- immutable applies to write/edit/move/delete/download (read/search/find still work)
- granted scopes are ignored

## MCP Extensions

### Preview Resources

Some tools expose preview artifacts through MCP resources.

- `edit_file` and `write_file` preview via `_meta.preview: true`.
- When `review_on_apply` is true (default), `edit_file` and `write_file` also generate review artifacts on non-preview calls.
- `review_on_apply` can be overridden per call via `_meta.policy`.
- By default, preview results include `_meta.ui.resourceUri` pointing to the shared static review UI at `ui://review/index.html`.
- The unified textual diff is also returned in `structuredContent.diff`.
- The review UI resource is available via `resources/list` and `resources/read`.
- `ui://` resources can be rendered using `mcp-view`, which injects them into an iframe.

### Tool Annotations

Tools include an `annotations` object to help clients choose the right tool.

- `scopes`: `read:file`, `write:file`, or `download:file`
- `priority`: `edit_file` is `1` and `write_file` is `0` (prefer edit_file)
- `group`: `filesystem`
- `intentTemplate`: optional, user-facing EBNF-like template describing the tool's action; supports optional segments `[...]` and dotted placeholders like `{paths.path}` (middleware can expand arrays).

### Requested/Granted Scopes

When a supported read or write request is outside the configured root or allowed roots (and `allow_escape` is off), the error response includes:

- `_meta.requested_scopes`: array of scope strings, e.g. `read:file:/abs/root` or `write:file:/abs/root`

Clients can retry the call with user-approved scopes by adding:

- `_meta.allowed_scopes`: string or array of scope strings

Scopes are structured as `read:file` / `write:file` so clients can grant broader scopes (e.g. `write:*`) if desired.

### Default Root

Unless an absolute path is provided, tools resolve paths relative to the default root.
Use `list_roots` to discover the default root (marked with `default: true`).

Preview resources are exposed via:

- `resources/list`: lists available static UI resources
- `resources/read`: reads a resource by URI (e.g., `ui://review/index.html`)
