use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct RpcClient {
	child: Child,
	stdin: ChildStdin,
	stdout: BufReader<ChildStdout>,
	next_id: u64,
}

impl RpcClient {
	fn spawn(root: &Path) -> Self {
		Self::spawn_with_env(root, &[])
	}
	fn spawn_with_env(root: &Path, envs: &[(&str, &str)]) -> Self {
		let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
		command.arg("--root").arg(root);
		Self::spawn_command(command, envs)
	}
	fn spawn_command(mut command: Command, envs: &[(&str, &str)]) -> Self {
		command
			.env_remove("MCP_ROOT")
			.env_remove("MCP_CONFIG")
			.env_remove("MCP_ALLOWED_ROOTS")
			.env_remove("POLYMR_FILE_ROOTS")
			.env("MCP_ALLOW_ESCAPE", "false")
			.env("MCP_OTEL_ENABLED", "false")
			.stdin(Stdio::piped())
			.stdout(Stdio::piped());
		for (key, value) in envs {
			command.env(key, value);
		}
		let mut child = command.spawn().expect("spawn mcp-fs");
		let stdin = child.stdin
			.take()
			.expect("stdin");
		let stdout = child.stdout
			.take()
			.expect("stdout");
		Self {
			child,
			stdin,
			stdout: BufReader::new(stdout),
			next_id: 1
		}
	}
	fn send(&mut self, method: &str, params: Value) -> Value {
		let id = self.next_id;
		self.next_id += 1;
		let req = json!({
			"jsonrpc": "2.0",
			"id": id,
			"method": method,
			"params": params
		});
		let line = serde_json::to_string(&req).expect("serialize request");
		writeln!(self.stdin, "{}", line).expect("write request");
		self.stdin
			.flush()
			.expect("flush request");
		let mut resp_line = String::new();
		loop {
			resp_line.clear();
			let bytes = self.stdout
				.read_line(&mut resp_line)
				.expect("read response");
			if bytes == 0 {
				panic!("mcp-fs exited unexpectedly");
			}
			let trimmed = resp_line.trim();
			if trimmed.is_empty() {
				continue;
			}
			let parsed: Value = match serde_json::from_str(trimmed) {
				Ok(value) => value,
				Err(_) => continue,
			};
			if parsed.get("id").and_then(Value::as_u64) == Some(id) {
				return parsed;
			}
		}
	}
}

impl Drop for RpcClient {
	fn drop(&mut self) {
		let _ = self.child.kill();
	}
}

fn write_text(path: &Path, contents: &str) {
	std::fs::create_dir_all(path.parent().unwrap()).expect("create parent");
	std::fs::write(path, contents).expect("write file");
}

fn text_lines(count: usize) -> String {
	(1..=count).map(|n| format!("line {}", n)).collect::<Vec<_>>().join("\n")
}

#[test]
fn working_directory_is_the_fallback_default_root() {
	let cwd = tempfile::tempdir().unwrap();
	let extra = tempfile::tempdir().unwrap();
	write_text(&cwd.path().join("sample.txt"), "from cwd");
	write_text(&extra.path().join("sample.txt"), "from extra root");
	let config = cwd.path().join("config.json");
	write_text(&config, &json!({"roots": [{"path": extra.path()}]}).to_string());
	for with_config in [false, true] {
		let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
		command.current_dir(cwd.path());
		if with_config {
			command.arg("--config").arg(&config);
		}
		let mut client = RpcClient::spawn_command(command, &[]);
		let mut check_read = |configuration: Option<Value>, path: &Path, expected: &str| {
			if let Some(configuration) = configuration {
				let response = client.send("initialize", json!({
					"capabilities": {"experimental": {"configuration": configuration}}
				}));
				assert!(response.get("result").is_some(), "{response}");
			}
			let response = client.send("tools/call", json!({
				"name": "read_file", "arguments": {"path": path}
			}));
			assert_eq!(response["result"]["structuredContent"]["content"], expected, "{response}");
		};
		check_read(None, Path::new("sample.txt"), "from cwd");
		if with_config {
			check_read(None, &extra.path().join("sample.txt"), "from extra root");
		}
		check_read(Some(json!({"roots": [{"path": extra.path(), "default": true}]})), Path::new("sample.txt"), "from extra root");
		check_read(Some(json!({"roots": []})), Path::new("sample.txt"), "from cwd");
	}
}

fn assert_workspace_roots(client: &mut RpcClient, expected: &[(&Path, bool)]) {
	let response = client.send("tools/call", json!({"name": "list_roots", "arguments": {}}));
	let roots = response["result"]["structuredContent"]["roots"].as_array().expect("roots");
	assert_eq!(roots.len(), expected.len(), "{response}");
	for (path, default) in expected {
		assert!(roots.contains(&json!({"path": path, "default": default})), "{response}");
	}
}

fn assert_workspace_read(client: &mut RpcClient, path: &Path, expected: &str) {
	let response = client.send("tools/call", json!({"name": "read_file", "arguments": {"path": path}}));
	assert_eq!(response["result"]["structuredContent"]["content"], expected, "{response}");
}

#[test]
fn polymr_file_roots_primary_only_uses_cwd_unless_explicit_root_is_set() {
	let base = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
	let primary = base.path().join("primary");
	let other = base.path().join("other");
	write_text(&primary.join("sample.txt"), "workspace");
	write_text(&other.join("sample.txt"), "other");
	let roots = json!([{"path": primary, "primary": true}]).to_string();
	for (cwd, explicit, expected, content) in [
		(&primary, None, &primary, "workspace"),
		(&other, None, &other, "other"),
		(&primary, Some(&other), &other, "other"),
	] {
		let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
		command.current_dir(cwd);
		if let Some(root) = explicit {
			command.arg("--root").arg(root);
		}
		let mut client = RpcClient::spawn_command(command, &[("POLYMR_FILE_ROOTS", &roots)]);
		if expected == &primary {
			assert_workspace_roots(&mut client, &[(&primary, true)]);
		}
		else {
			assert_workspace_roots(&mut client, &[(&primary, false), (&other, true)]);
		}
		assert_workspace_read(&mut client, Path::new("sample.txt"), content);
		assert_workspace_read(&mut client, &primary.join("sample.txt"), "workspace");
	}
}

#[test]
fn polymr_file_roots_survive_config_and_initialize_precedence() {
	let base = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
	let primary = base.path().join("primary");
	let linked = base.path().join("linked files, notes");
	let extra = base.path().join("extra");
	let configured = base.path().join("configured");
	for (path, content) in [(&primary, "workspace"), (&linked, "linked"), (&extra, "extra"), (&configured, "config")] {
		write_text(&path.join("sample.txt"), content);
	}
	let roots = json!([
		{"path": linked, "primary": false}, {"path": primary, "primary": true}, {"path": linked.join("."), "primary": false}
	]).to_string();
	let config = base.path().join("config.json");
	write_text(&config, &json!({"roots": [{"path": configured, "default": true}]}).to_string());
	let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
	command.current_dir(&primary);
	let envs = [("POLYMR_FILE_ROOTS", roots.as_str()), ("MCP_ALLOWED_ROOTS", extra.to_str().unwrap())];
	{
		let mut legacy = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
		legacy.current_dir(&primary);
		let mut legacy = RpcClient::spawn_command(legacy, &envs[1..]);
		assert_workspace_roots(&mut legacy, &[(&primary, true), (&extra, false)]);
	}
	{
		let mut additive = RpcClient::spawn_command(command, &envs);
		assert_workspace_roots(&mut additive, &[(&primary, true), (&extra, false), (&linked, false)]);
	}
	let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
	command.current_dir(&primary).arg("--config").arg(&config);
	let mut client = RpcClient::spawn_command(command, &envs);
	assert_workspace_roots(&mut client, &[(&configured, true), (&primary, false), (&linked, false)]);
	assert_workspace_read(&mut client, Path::new("sample.txt"), "config");
	assert_workspace_read(&mut client, &linked.join("sample.txt"), "linked");

	for (roots, expected, content) in [
		(json!([{"path": extra, "default": true}]), vec![(extra.as_path(), true), (&primary, false), (&linked, false)], "extra"),
		(json!([]), vec![(primary.as_path(), true), (&linked, false)], "workspace"),
	] {
		let response = client.send("initialize", json!({
			"capabilities": {"experimental": {"configuration": {"roots": roots}}}
		}));
		assert!(response.get("result").is_some(), "{response}");
		assert_workspace_roots(&mut client, &expected);
		assert_workspace_read(&mut client, Path::new("sample.txt"), content);
		assert_workspace_read(&mut client, &primary.join("sample.txt"), "workspace");
		assert_workspace_read(&mut client, &linked.join("sample.txt"), "linked");
	}
}

#[test]
fn polymr_file_roots_keep_configured_immutability_for_duplicates_and_children() {
	let base = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
	let configured = base.path().join("configured");
	let nested = configured.join("nested");
	let sample = configured.join("sample.txt");
	let nested_sample = nested.join("sample.txt");
	write_text(&sample, "original");
	write_text(&nested_sample, "original");
	write_text(&nested.join("hidden.txt"), "hidden");
	#[cfg(unix)]
	let duplicate = {
		let alias = base.path().join("alias");
		std::os::unix::fs::symlink(&configured, &alias).unwrap();
		alias
	};
	#[cfg(not(unix))]
	let duplicate = configured.join(".");
	let roots = json!([{"path": configured, "primary": true}, {"path": nested, "primary": false}]).to_string();
	let config = base.path().join("config.json");
	write_text(&config, &json!({"roots": [{
		"path": duplicate, "default": true, "immutable": ["sample.txt", "nested/sample.txt"], "deny": ["nested/hidden.txt"]
	}]}).to_string());
	let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
	command.current_dir(&configured).arg("--config").arg(&config);
	let mut client = RpcClient::spawn_command(command, &[("POLYMR_FILE_ROOTS", &roots)]);
	let assert_immutable = |client: &mut RpcClient, path: &Path| {
		let response = client.send("tools/call", json!({
			"name": "write_file", "arguments": {"path": path, "content": "changed"}
		}));
		assert_eq!(response["result"]["structuredContent"]["code"], "PATH_IMMUTABLE", "{response}");
		assert_eq!(std::fs::read_to_string(path).unwrap(), "original");
	};
	let configured_display = if cfg!(unix) { duplicate.as_path() } else { configured.as_path() };
	assert_workspace_roots(&mut client, &[(configured_display, true), (&nested, false)]);
	assert_immutable(&mut client, &sample);
	assert_immutable(&mut client, &nested_sample);
	let response = client.send("tools/call", json!({
		"name": "read_file", "arguments": {"path": nested.join("hidden.txt")}
	}));
	assert_eq!(response["result"]["isError"], true, "{response}");
	assert!(response["result"]["structuredContent"]["message"].as_str().unwrap().contains("path blocked by policy"), "{response}");

	let response = client.send("initialize", json!({"capabilities": {"experimental": {"configuration": {"roots": [
		{"path": configured, "default": true, "immutable": ["nested/sample.txt"]}
	]}}}}));
	assert!(response.get("result").is_some(), "{response}");
	assert_workspace_roots(&mut client, &[(&configured, true), (&nested, false)]);
	assert_immutable(&mut client, &nested_sample);
}

#[test]
fn polymr_file_roots_rejects_malformed_supplied_values() {
	let base = tempfile::tempdir_in(std::env::temp_dir().canonicalize().unwrap()).unwrap();
	let file = base.path().join("sample.txt");
	write_text(&file, "not a directory");
	let path = base.path();
	let cases = [
		(String::new(), "expected a JSON array"),
		("not JSON".into(), "expected a JSON array"),
		(json!({"path": path, "primary": true}).to_string(), "expected a JSON array"),
		(json!([[path, true]]).to_string(), "expected a JSON array"),
		(json!([{"path": path}]).to_string(), "expected a JSON array"),
		(json!([{"path": path, "primary": "true"}]).to_string(), "expected a JSON array"),
		(json!([{"path": 123, "primary": true}]).to_string(), "expected a JSON array"),
		(json!([{"path": path, "primary": true, "default": true}]).to_string(), "expected a JSON array"),
		(json!([]).to_string(), "exactly one primary"),
		(json!([{"path": path, "primary": false}]).to_string(), "exactly one primary"),
		(json!([{"path": path, "primary": true}, {"path": path, "primary": true}]).to_string(), "exactly one primary"),
		(json!([{"path": path, "primary": true}, {"path": "relative", "primary": false}]).to_string(), "path must be absolute"),
		(json!([{"path": path.join("missing"), "primary": true}]).to_string(), "cannot resolve directory"),
		(json!([{"path": file, "primary": true}]).to_string(), "path must be a directory"),
	];
	for (value, expected) in cases {
		let output = Command::new(env!("CARGO_BIN_EXE_mcp-fs"))
			.current_dir(path).env_remove("MCP_CONFIG").env_remove("MCP_ROOT")
			.env("POLYMR_FILE_ROOTS", &value).output().unwrap();
		let stderr = String::from_utf8_lossy(&output.stderr);
		assert!(!output.status.success() && output.stdout.is_empty(), "{value}: {output:?}");
		assert!(stderr.contains("invalid POLYMR_FILE_ROOTS") && stderr.contains(expected), "{value}: {stderr}");
	}
	#[cfg(unix)]
	{
		use std::os::unix::ffi::OsStrExt;

		let output = Command::new(env!("CARGO_BIN_EXE_mcp-fs"))
			.current_dir(path).env_remove("MCP_CONFIG").env_remove("MCP_ROOT")
			.env("POLYMR_FILE_ROOTS", std::ffi::OsStr::from_bytes(b"\xff")).output().unwrap();
		let stderr = String::from_utf8_lossy(&output.stderr);
		assert!(!output.status.success() && output.stdout.is_empty(), "{output:?}");
		assert!(stderr.contains("invalid POLYMR_FILE_ROOTS: expected UTF-8 JSON"), "{stderr}");
	}
}

#[test]
fn fallback_root_respects_blocked_nested_roots() {
	let cwd = tempfile::tempdir().unwrap();
	let nested = cwd.path().join("nested");
	write_text(&cwd.path().join("visible.txt"), "marker");
	write_text(&nested.join("hidden.txt"), "marker");
	let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
	command.current_dir(cwd.path());
	let mut client = RpcClient::spawn_command(command, &[]);
	let init = client.send("initialize", json!({"capabilities": {"experimental": {
		"configuration": {"roots": [{"path": "nested"}]}
	}}}));
	assert!(init.get("result").is_some(), "{init}");
	let meta = json!({"policy": {"roots": [{"path": "nested", "blocked": true}]}});
	let read = client.send("tools/call", json!({
		"name": "read_file", "arguments": {"path": "nested/hidden.txt"}, "_meta": meta
	}));
	assert_eq!(read["result"]["isError"], true, "{read}");
	let find = client.send("tools/call", json!({
		"name": "find_files", "arguments": {"pattern": "\\.txt$"}, "_meta": meta
	}));
	assert_eq!(find["result"]["structuredContent"]["matches"], json!(["visible.txt"]), "{find}");
	let search = client.send("tools/call", json!({
		"name": "search_files", "arguments": {"pattern": "marker"}, "_meta": meta
	}));
	let files = search["result"]["structuredContent"]["files"].as_array().unwrap();
	assert_eq!(files.len(), 1, "{search}");
	assert_eq!(files[0]["path"], "visible.txt", "{search}");
}

#[test]
fn read_file_with_start_line() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("sample.txt");
	write_text(&file, &text_lines(6));
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "read_file",
			"arguments": { "path": "sample.txt", "start_line": 5, "limit": 2 }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(structured.get("count").and_then(Value::as_u64), Some(2));
	assert_eq!(structured.get("total").and_then(Value::as_u64), Some(6));
	let content = structured.get("content")
		.and_then(Value::as_str)
		.expect("content");
	assert!(content.contains("line 5"));
	assert!(content.contains("line 6"));
}

#[test]
fn read_file_limit_zero_reads_full_file() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("full.txt");
	write_text(&file, &text_lines(4));
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send("tools/call", json!({
		"name": "read_file",
		"arguments": { "path": "full.txt", "limit": 0 }
	}));
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(structured.get("count").and_then(Value::as_u64), Some(4));
	assert_eq!(structured.get("total").and_then(Value::as_u64), Some(4));
	let content = structured.get("content")
		.and_then(Value::as_str)
		.expect("content");
	assert!(content.contains("line 1"));
	assert!(content.contains("line 4"));
}

#[test]
fn read_file_empty_range_returns_code() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("tiny.txt");
	write_text(&file, "one\ntwo\nthree");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "read_file",
			"arguments": { "path": "tiny.txt", "start_line": 10, "limit": 5 }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(
		structured.get("code").and_then(Value::as_str),
		Some("EMPTY_RANGE")
	);
	let message = result.get("_meta")
		.and_then(|meta| meta.get("displayMessage"))
		.and_then(Value::as_str)
		.unwrap_or("");
	assert!(message.contains("No lines returned"));
}

#[test]
fn read_multiple_files_basic() {
	let root = tempfile::tempdir().expect("tempdir");
	let one = root.path().join("one.txt");
	let two = root.path().join("two.txt");
	write_text(&one, "alpha\nbeta");
	write_text(&two, "gamma\ndelta\nepsilon");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "read_multiple_files",
			"arguments": { "paths": [
                { "path": "one.txt" },
                { "path": "two.txt" }
            ] }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	let files = structured.get("files")
		.and_then(Value::as_array)
		.expect("files");
	assert_eq!(files.len(), 2);
}

#[test]
fn read_multiple_files_missing_file() {
	let root = tempfile::tempdir().expect("tempdir");
	let one = root.path().join("one.txt");
	write_text(&one, "alpha\nbeta");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "read_multiple_files",
			"arguments": { "paths": [
                { "path": "one.txt" },
                { "path": "missing.txt" }
            ] }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	let files = structured.get("files")
		.and_then(Value::as_array)
		.expect("files");
	let missing = files.iter()
		.find(|item| item.get("path").and_then(Value::as_str) == Some("missing.txt"))
		.expect("missing entry");
	assert_eq!(
		missing.get("code").and_then(Value::as_str),
		Some("FILE_NOT_FOUND")
	);
}

#[test]
fn image_and_text_mcp_shapes() {
	let root = tempfile::tempdir().expect("tempdir");
	let png = [b"\x89PNG\r\n\x1a\n".as_slice(), &[0,0,0,13], b"IHDR", &[0,0,0,1,0,0,0,1,8,2,0,0,0], &[0,0,0,0], &[0,0,0,0], b"IEND", &[0,0,0,0]].concat();
	let gif = [b"GIF89a".as_slice(), &[1,0,1,0,0,0,0], &[0x3b]].concat();
	std::fs::write(root.path().join("one.png"), &png).expect("png");
	std::fs::write(root.path().join("two.gif"), &gif).expect("gif");
	write_text(&root.path().join("icon.svg"), "<svg>ok</svg>");
	let mut client = RpcClient::spawn(root.path());
	let list = client.send("tools/list", json!({}));
	let tools = list["result"]["tools"].as_array().expect("tools");
	for name in ["read_file", "read_multiple_files"] {
		let schema = &tools.iter().find(|tool| tool["name"] == name).expect("tool")["outputSchema"];
		let props = if name == "read_file" { &schema["properties"] } else { &schema["properties"]["files"]["items"]["properties"] };
		assert_eq!(props["type"]["default"], "text");
		assert_eq!(props["mimeType"]["default"], "text/plain");
		assert!(schema.get("oneOf").is_none());
	}
	let single = client.send("tools/call", json!({"name":"read_file","arguments":{"path":"one.png"}}));
	let result = &single["result"];
	assert_eq!(result["structuredContent"]["type"], "image");
	assert_eq!(result["structuredContent"]["mimeType"], "image/png");
	assert_eq!(result["structuredContent"]["content"], result["content"][1]["data"]);
	assert_eq!(result["content"][1]["mimeType"], "image/png");
	assert_eq!(STANDARD.decode(result["content"][1]["data"].as_str().unwrap()).unwrap(), png);
	assert!(result["structuredContent"].get("count").is_none());
	assert!(!result["content"][0]["text"].as_str().unwrap().contains(result["content"][1]["data"].as_str().unwrap()));
	let batch = client.send("tools/call", json!({"name":"read_multiple_files","arguments":{"paths":[{"path":"one.png"},{"path":"icon.svg"},{"path":"two.gif"},{"path":"missing.txt"}]}}));
	let files = batch["result"]["structuredContent"]["files"].as_array().unwrap();
	assert_eq!(files.len(), 4);
	assert_eq!(files[1]["type"], "text");
	assert_eq!(files[1]["mimeType"], "text/plain");
	assert_eq!(files[1]["content"], "<svg>ok</svg>");
	assert_eq!(files[3]["code"], "FILE_NOT_FOUND");
	let blocks = batch["result"]["content"].as_array().unwrap();
	assert_eq!(blocks.iter().map(|block| block["type"].as_str().unwrap()).collect::<Vec<_>>(), ["text","image","text","text","image","text"]);
	assert!(blocks[0]["text"].as_str().unwrap().contains("one.png"));
	assert_eq!(blocks[1]["data"], files[0]["content"]);
	assert_eq!(blocks[4]["data"], files[2]["content"]);
	assert_eq!(STANDARD.decode(blocks[4]["data"].as_str().unwrap()).unwrap(), gif);
	assert!(blocks[2]["text"].as_str().unwrap().contains("icon.svg"));
}

#[test]
fn image_limits_and_errors() {
	let root = tempfile::tempdir().expect("tempdir");
	std::fs::write(root.path().join("large.png"), [b"\x89PNG\r\n\x1a\n".as_slice(), &vec![0u8; 4 * 1024 * 1024]].concat()).unwrap();
	std::fs::write(root.path().join("bad.gif"), b"GIF89a1234").unwrap();
	std::fs::write(root.path().join("unknown.bmp"), b"BM1234").unwrap();
	let mut client = RpcClient::spawn(root.path());
	for (path, expected) in [("large.png", "exceeds read limit"), ("bad.gif", "corrupt"), ("unknown.bmp", "unsupported")] {
		let response = client.send("tools/call", json!({"name":"read_file","arguments":{"path":path}}));
		assert_eq!(response["result"]["isError"], true);
		assert!(response["result"]["structuredContent"]["message"].as_str().unwrap().contains(expected));
	}
	let response = client.send("tools/call", json!({"name":"read_file","arguments":{"path":"bad.gif","start_line":1}}));
	assert!(response["result"]["structuredContent"]["message"].as_str().unwrap().contains("line selection"));
	let response = client.send("tools/call", json!({"name":"read_multiple_files","arguments":{"paths":[{"path":"bad.gif"},{"path":"large.png"},{"path":"unknown.bmp"}]}}));
	let files = response["result"]["structuredContent"]["files"].as_array().unwrap();
	assert_eq!(files[0]["code"], "UNSUPPORTED_IMAGE");
	assert_eq!(files[1]["code"], "IMAGE_TOO_LARGE");
	assert_eq!(files[2]["code"], "UNSUPPORTED_IMAGE");
}

#[test]
fn read_file_binary_basic() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("data.bin");
	std::fs::write(&file, [0u8, 1u8, 2u8, 3u8]).expect("write binary");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "read_file_binary",
			"arguments": { "path": "data.bin", "offset": 1, "limit": 2 }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(structured.get("bytes_read").and_then(Value::as_u64), Some(2));
	assert_eq!(structured.get("total_bytes").and_then(Value::as_u64), Some(4));
	let content = structured.get("content_base64")
		.and_then(Value::as_str)
		.expect("content_base64");
	let expected = STANDARD.encode([1u8, 2u8]);
	assert_eq!(content, expected);
}

#[test]
fn read_file_binary_limit_zero_reads_full_file() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("full.bin");
	std::fs::write(&file, [5u8, 6u8, 7u8]).expect("write binary");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send("tools/call", json!({
		"name": "read_file_binary",
		"arguments": { "path": "full.bin", "limit": 0 }
	}));
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(structured.get("bytes_read").and_then(Value::as_u64), Some(3));
	let content = structured.get("content_base64")
		.and_then(Value::as_str)
		.expect("content_base64");
	let expected = STANDARD.encode([5u8, 6u8, 7u8]);
	assert_eq!(content, expected);
}

#[test]
fn read_multiple_files_binary_basic() {
	let root = tempfile::tempdir().expect("tempdir");
	let one = root.path().join("one.bin");
	let two = root.path().join("two.bin");
	std::fs::write(&one, [10u8, 11u8]).expect("write one");
	std::fs::write(&two, [20u8, 21u8, 22u8]).expect("write two");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "read_multiple_files_binary",
			"arguments": { "paths": [
                { "path": "one.bin" },
                { "path": "two.bin", "offset": 1, "limit": 1 }
            ] }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	let files = structured.get("files")
		.and_then(Value::as_array)
		.expect("files");
	assert_eq!(files.len(), 2);
	let one_content = files[0].get("content_base64")
		.and_then(Value::as_str)
		.unwrap_or("");
	let two_content = files[1].get("content_base64")
		.and_then(Value::as_str)
		.unwrap_or("");
	assert_eq!(one_content, STANDARD.encode([10u8, 11u8]));
	assert_eq!(two_content, STANDARD.encode([21u8]));
}

#[test]
fn requested_scopes_ping_pong() {
	let base = tempfile::tempdir().expect("tempdir");
	let root_dir = base.path().join("root");
	let external_dir = base.path().join("external");
	std::fs::create_dir_all(&root_dir).expect("root dir");
	std::fs::create_dir_all(&external_dir).expect("external dir");
	let external_file = external_dir.join("data.txt");
	write_text(&external_file, "outside root");
	let mut client = RpcClient::spawn(&root_dir);
	let rel_to_external = PathBuf::from("..")
		.join("external")
		.join("data.txt")
		.to_string_lossy()
		.to_string();
	let resp = client.send("tools/call", json!({
		"name": "read_file",
		"arguments": { "path": rel_to_external }
	}));
	let meta = resp.get("result")
		.and_then(|result| result.get("_meta"))
		.expect("meta");
	let scopes = meta.get("requested_scopes")
		.and_then(Value::as_array)
		.expect("requested_scopes");
	assert!(!scopes.is_empty());
	let scope = scopes[0].as_str()
		.expect("scope string")
		.to_string();
	let resp = client.send(
		"tools/call",
		json!({
			"name": "read_file",
			"arguments": { "path": "../external/data.txt" },
			"_meta": { "allowed_scopes": [scope] }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	let content = structured.get("content")
		.and_then(Value::as_str)
		.expect("content");
	assert!(content.contains("outside root"));
}

#[test]
fn write_file_preview_and_apply() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("write.txt");
	write_text(&file, "alpha");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "write_file",
			"arguments": { "path": "write.txt", "content": "beta", "mode": "overwrite" },
			"_meta": { "preview": true }
		})
	);
	let result = resp.get("result").expect("result");
	let meta = result.get("_meta").expect("meta");
	assert_eq!(
		meta.get("displayMessage").and_then(Value::as_str),
		Some("Preview generated for write.txt. No changes were applied.")
	);
	assert_eq!(
		meta.get("ui")
		.and_then(|ui| ui.get("resourceUri"))
		.and_then(Value::as_str),
		Some("ui://review/index.html")
	);
	let content = result.get("content")
		.and_then(Value::as_array)
		.expect("content");
	let text = content.get(0)
		.and_then(|item| item.get("text"))
		.and_then(Value::as_str)
		.expect("content text");
	assert!(text.contains("Wrote"));
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(structured.get("path").and_then(Value::as_str), Some("write.txt"));
	assert_eq!(structured.get("original").and_then(Value::as_str), Some("alpha"));
	assert_eq!(structured.get("new").and_then(Value::as_str), Some("beta"));
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "alpha");
	let resp = client.send(
		"tools/call",
		json!({
			"name": "write_file",
			"arguments": { "path": "write.txt", "content": "beta", "mode": "overwrite" }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(
		structured.get("path").and_then(Value::as_str),
		Some("write.txt")
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "beta");
}

#[test]
fn write_file_review_on_apply_default() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("review.txt");
	write_text(&file, "alpha");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "write_file",
			"arguments": { "path": "review.txt", "content": "beta", "mode": "overwrite" }
		})
	);
	let result = resp.get("result").expect("result");
	let meta = result.get("_meta").expect("meta");
	assert!(meta.get("displayMessage").and_then(Value::as_str).is_some());
	assert_eq!(
		meta.get("ui")
		.and_then(|ui| ui.get("resourceUri"))
		.and_then(Value::as_str),
		Some("ui://review/index.html")
	);
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(structured.get("original").and_then(Value::as_str), Some("alpha"));
	assert_eq!(structured.get("new").and_then(Value::as_str), Some("beta"));
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "beta");
}

#[test]
fn write_file_review_on_apply_disabled() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("review-disabled.txt");
	write_text(&file, "alpha");
	let mut client = RpcClient::spawn(root.path());
	client.send("initialize", json!({
		"capabilities": {
                "experimental": {
                    "configuration": {
                        "review_on_apply": false
                    }
                }
            }
	}));
	let resp = client.send(
		"tools/call",
		json!({
			"name": "write_file",
			"arguments": { "path": "review-disabled.txt", "content": "beta", "mode": "overwrite" }
		})
	);
	let result = resp.get("result").expect("result");
	let meta = result.get("_meta").expect("meta");
	assert!(meta.get("displayMessage").and_then(Value::as_str).is_some());
	assert!(meta.get("ui").is_none());
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "beta");
}

#[test]
fn write_file_review_on_apply_policy_override() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("review-policy.txt");
	write_text(&file, "alpha");
	let mut client = RpcClient::spawn(root.path());
	client.send("initialize", json!({
		"capabilities": {
                "experimental": {
                    "configuration": {
                        "review_on_apply": false
                    }
                }
            }
	}));
	let resp = client.send(
		"tools/call",
		json!({
			"name": "write_file",
			"arguments": { "path": "review-policy.txt", "content": "beta", "mode": "overwrite" },
			"_meta": {
                "policy": {
                    "review_on_apply": true
                }
            }
		})
	);
	let result = resp.get("result").expect("result");
	let meta = result.get("_meta").expect("meta");
	assert!(meta.get("displayMessage").and_then(Value::as_str).is_some());
	assert_eq!(
		meta.get("ui")
		.and_then(|ui| ui.get("resourceUri"))
		.and_then(Value::as_str),
		Some("ui://review/index.html")
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "beta");
}

#[test]
fn edit_file_preview_and_apply() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit.txt");
	write_text(&file, "one\ntwo\nthree");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
                "path": "edit.txt",
                "edits": [
                    { "find": "two", "replace": "TWO" }
                ]
            },
			"_meta": { "preview": true }
		})
	);
	let result = resp.get("result").expect("result");
	let meta = result.get("_meta").expect("meta");
	assert!(meta.get("displayMessage").and_then(Value::as_str).is_some());
	assert_eq!(
		meta.get("ui")
		.and_then(|ui| ui.get("resourceUri"))
		.and_then(Value::as_str),
		Some("ui://review/index.html")
	);
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(
		structured.get("original").and_then(Value::as_str),
		Some("one\ntwo\nthree")
	);
	assert_eq!(
		structured.get("new").and_then(Value::as_str),
		Some("one\nTWO\nthree")
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert!(current.contains("two"));
	let resp = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
                "path": "edit.txt",
                "edits": [
                    { "find": "two", "replace": "TWO" }
                ]
            }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	assert_eq!(
		structured.get("path").and_then(Value::as_str),
		Some("edit.txt")
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert!(current.contains("TWO"));
}

#[test]
fn edit_file_whitespace_tolerant_match_enabled() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace.txt");
	write_text(&file, "one\n\t  two\nthree");
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let _ = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace.txt",
				"edits": [
					{ "find": "  \ttwo", "replace": "TWO" }
				]
			}
		})
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "one\nTWO\nthree");
}

#[test]
fn edit_file_whitespace_tolerant_single_line_preserves_indent_without_find_leading() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-single-no-leading.txt");
	write_text(&file, "\t\tcomments = 1;\nother");
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let _ = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-single-no-leading.txt",
				"edits": [
					{ "find": "comments = 1;", "replace": "comments = 2;" }
				]
			}
		})
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "\t\tcomments = 2;\nother");
}

#[test]
fn edit_file_whitespace_tolerant_single_line_replaces_indent_with_find_leading() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-single-leading.txt");
	write_text(&file, "\t\tcomments = 1;\nother");
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let _ = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-single-leading.txt",
				"edits": [
					{ "find": "\tcomments = 1;", "replace": "  comments = 2;" }
				]
			}
		})
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "  comments = 2;\nother");
}

#[test]
fn edit_file_whitespace_tolerant_multiline_rules() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-multiline.txt");
	write_text(&file, "\t\tcomments = 1;\n\t\tcomments += 1;\nend");
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let _ = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-multiline.txt",
				"edits": [
					{
						"find": "comments = 1;\n\tcomments += 1;",
						"replace": "comments = 2;\n  comments += 2;"
					}
				]
			}
		})
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "\t\tcomments = 2;\n  comments += 2;\nend");
}

#[test]
fn edit_file_whitespace_tolerant_single_line_find_multiline_replace_preserves_indent() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-single-multiline.txt");
	write_text(&file, "\t\tcomments = 1;\nend");
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let _ = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-single-multiline.txt",
				"edits": [
					{
						"find": "comments = 1;",
						"replace": "comments = 2;\ncomments += 2;"
					}
				]
			}
		})
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "\t\tcomments = 2;\n\t\tcomments += 2;\nend");
}

#[test]
fn edit_file_whitespace_tolerant_does_not_strip_inline_spaces() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-inline.txt");
	write_text(&file, "\t\tsettings.primaryEnabled = config.primaryEnabled ?? false;\nend");
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let _ = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-inline.txt",
				"edits": [
					{
						"find": "settings.primaryEnabled",
						"replace": "settings.primaryEnabled"
					}
				]
			}
		})
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "\t\tsettings.primaryEnabled = config.primaryEnabled ?? false;\nend");
}

#[test]
fn edit_file_whitespace_tolerant_single_line_keeps_indent_when_replace_matches_find() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-single-keep-indent.txt");
	write_text(&file, "\t\t\t\tvalue = total;\nend");
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let _ = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-single-keep-indent.txt",
				"edits": [
					{
						"find": "\t\t\t\tvalue = total;",
						"replace": "\t\t\t\tvalue = total + extra;"
					}
				]
			}
		})
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "\t\t\t\tvalue = total + extra;\nend");
}

#[test]
fn edit_file_whitespace_tolerant_match_default_off() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-default.txt");
	write_text(&file, "one\n  two\nthree");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-default.txt",
				"edits": [
					{ "find": "\ttwo", "replace": "TWO" }
				]
			}
		})
	);
	let result = resp.get("result").expect("result");
	assert_eq!(result.get("isError").and_then(Value::as_bool), Some(true));
	let message = result.get("structuredContent")
		.and_then(|content| content.get("message"))
		.and_then(Value::as_str)
		.unwrap_or("");
	assert!(message.contains("find text not found"));
}

#[test]
fn edit_file_whitespace_tolerant_match_not_unique() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-unique.txt");
	write_text(&file, "one\n  two\n\ttwo\nthree");
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let resp = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-unique.txt",
				"edits": [
					{ "find": "  \ttwo", "replace": "TWO" }
				]
			}
		})
	);
	let result = resp.get("result").expect("result");
	assert_eq!(result.get("isError").and_then(Value::as_bool), Some(true));
	let message = result.get("structuredContent")
		.and_then(|content| content.get("message"))
		.and_then(Value::as_str)
		.unwrap_or("");
	assert!(message.contains("find text not unique"));
}

#[test]
fn edit_file_whitespace_tolerant_matches_java_query_indentation() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-java-query.txt");
	write_text(
		&file,
		concat!(
			"private TenantMembership requireMembership(Session session, UUID userId) {\n",
			"\t\tif (userId == null) {\n",
			"\t\t\tthrow new IllegalArgumentException(\"Current user is required\");\n",
			"\t\t}\n",
			"\t\treturn entityManager.createQuery(\n",
			"\t\t\t\t\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\r\n",
			"\t\t\t\tTenantMembership.class\n",
			"\t\t\t)\n",
			"\t\t\t.setParameter(\"tenantId\", session.tenant.id)\n",
			"\t\t\t.setParameter(\"userId\", userId)\n",
			"\t\t\t.getResultStream()\n",
			"\t\t\t.findFirst()\n",
			"\t\t\t.orElseThrow(() -> new IllegalArgumentException(\"Current user is not a workspace member\"));\n",
			"\t}\n"
		)
	);
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let resp = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-java-query.txt",
				"edits": [
					{
						"find": concat!(
							"private TenantMembership requireMembership(Session session, UUID userId) {\n",
							"\t\tif (userId == null) {\n",
							"\t\t\tthrow new IllegalArgumentException(\"Current user is required\");\n",
							"\t\t}\n",
							"\t\treturn entityManager.createQuery(\n",
							"\t\t\t\t\t\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\n",
							"\t\t\t\t\tTenantMembership.class\n",
							"\t\t\t)\n",
							"\t\t\t.setParameter(\"tenantId\", session.tenant.id)\n",
							"\t\t\t.setParameter(\"userId\", userId)\n",
							"\t\t\t.getResultStream()\n",
							"\t\t\t.findFirst()\n",
							"\t\t\t.orElseThrow(() -> new IllegalArgumentException(\"Current user is not a workspace member\"));\n",
							"\t}\n"
						),
						"replace": "it works\n"
					}
				]
			}
		})
	);
	let result = resp.get("result").expect("result");
	assert_ne!(result.get("isError").and_then(Value::as_bool), Some(true), "{:?}", result);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "it works\r\n");
	assert!(!current.contains("requireMembership"));
}

#[test]
fn edit_file_whitespace_tolerant_matches_multiline_find_without_inner_indent() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-multiline-no-inner-indent.txt");
	write_text(
		&file,
		concat!(
			"return entityManager.createQuery(\n",
			"\t\t\t\t\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\n",
			"\t\t\t\tTenantMembership.class\n",
			"\t\t\t)\n"
		)
	);
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let resp = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-multiline-no-inner-indent.txt",
				"edits": [
					{
						"find": concat!(
							"return entityManager.createQuery(\n",
							"\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\n",
							"TenantMembership.class\n",
							")\n"
						),
						"replace": concat!(
							"return entityManager.createQuery(\n",
							"\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\n",
							"TenantMembership.class\n",
							")\n"
						)
					}
				]
			}
		})
	);
	let result = resp.get("result").expect("result");
	assert_ne!(result.get("isError").and_then(Value::as_bool), Some(true), "{:?}", result);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(
		current,
		concat!(
			"return entityManager.createQuery(\n",
			"\t\t\t\t\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\n",
			"\t\t\t\tTenantMembership.class\n",
			"\t\t\t)\n"
		)
	);
}

#[test]
fn edit_file_whitespace_tolerant_matches_java_query_with_crlf() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-java-query-crlf.txt");
	write_text(
		&file,
		concat!(
			"private TenantMembership requireMembership(Session session, UUID userId) {\r\n",
			"\t\tif (userId == null) {\r\n",
			"\t\t\tthrow new IllegalArgumentException(\"Current user is required\");\r\n",
			"\t\t}\r\n",
			"\t\treturn entityManager.createQuery(\r\n",
			"\t\t\t\t\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\r\n",
			"\t\t\t\tTenantMembership.class\r\n",
			"\t\t\t)\r\n",
			"\t\t\t.setParameter(\"tenantId\", session.tenant.id)\r\n",
			"\t\t\t.setParameter(\"userId\", userId)\r\n",
			"\t\t\t.getResultStream()\r\n",
			"\t\t\t.findFirst()\r\n",
			"\t\t\t.orElseThrow(() -> new IllegalArgumentException(\"Current user is not a workspace member\"));\r\n",
			"\t}\r\n"
		)
	);
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let resp = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-java-query-crlf.txt",
				"edits": [
					{
						"find": concat!(
							"private TenantMembership requireMembership(Session session, UUID userId) {\n",
							"\t\tif (userId == null) {\n",
							"\t\t\tthrow new IllegalArgumentException(\"Current user is required\");\n",
							"\t\t}\n",
							"\t\treturn entityManager.createQuery(\n",
							"\t\t\t\t\t\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\n",
							"\t\t\t\t\tTenantMembership.class\n",
							"\t\t\t)\n",
							"\t\t\t.setParameter(\"tenantId\", session.tenant.id)\n",
							"\t\t\t.setParameter(\"userId\", userId)\n",
							"\t\t\t.getResultStream()\n",
							"\t\t\t.findFirst()\n",
							"\t\t\t.orElseThrow(() -> new IllegalArgumentException(\"Current user is not a workspace member\"));\n",
							"\t}\n"
						),
						"replace": "it works\n"
					}
				]
			}
		})
	);
	let result = resp.get("result").expect("result");
	assert_ne!(result.get("isError").and_then(Value::as_bool), Some(true), "{:?}", result);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "it works\r\n");
	assert!(!current.contains("requireMembership"));
}

#[test]
fn edit_file_whitespace_tolerant_deletes_exact_llm_java_payload() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("edit-whitespace-java-llm-delete.txt");
	write_text(
		&file,
		concat!(
			"\tprivate TenantMembership requireMembership(Session session, UUID userId) {\n",
			"\t\tif (userId == null) {\n",
			"\t\t\tthrow new IllegalArgumentException(\"Current user is required\");\n",
			"\t\t}\n",
			"\t\treturn entityManager.createQuery(\n",
			"\t\t\t\t\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\n",
			"\t\t\t\tTenantMembership.class\n",
			"\t\t\t)\n",
			"\t\t\t.setParameter(\"tenantId\", session.tenant.id)\n",
			"\t\t\t.setParameter(\"userId\", userId)\n",
			"\t\t\t.getResultStream()\n",
			"\t\t\t.findFirst()\n",
			"\t\t\t.orElseThrow(() -> new IllegalArgumentException(\"Current user is not a workspace member\"));\n",
			"\t}\n"
		)
	);
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_EDIT_IGNORE_WHITESPACE", "true")]);
	let resp = client.send(
		"tools/call",
		json!({
			"name": "edit_file",
			"arguments": {
				"path": "edit-whitespace-java-llm-delete.txt",
				"edits": [
					{
						"find": concat!(
							"\tprivate TenantMembership requireMembership(Session session, UUID userId) {\n",
							"\t\tif (userId == null) {\n",
							"\t\t\tthrow new IllegalArgumentException(\"Current user is required\");\n",
							"\t\t}\n",
							"\t\treturn entityManager.createQuery(\n",
							"\t\t\t\t\t\"select m from TenantMembership m where m.tenant.id = :tenantId and m.user.id = :userId\",\n",
							"\t\t\t\t\tTenantMembership.class\n",
							"\t\t\t)\n",
							"\t\t\t.setParameter(\"tenantId\", session.tenant.id)\n",
							"\t\t\t.setParameter(\"userId\", userId)\n",
							"\t\t\t.getResultStream()\n",
							"\t\t\t.findFirst()\n",
							"\t\t\t.orElseThrow(() -> new IllegalArgumentException(\"Current user is not a workspace member\"));\n",
							"\t}"
						),
						"replace": ""
					}
				]
			}
		})
	);
	let result = resp.get("result").expect("result");
	assert_ne!(result.get("isError").and_then(Value::as_bool), Some(true), "{:?}", result);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "\n");
	assert!(!current.contains("requireMembership"));
}

#[test]
fn write_file_append_and_prepend() {
	let root = tempfile::tempdir().expect("tempdir");
	let file = root.path().join("append.txt");
	write_text(&file, "one");
	let mut client = RpcClient::spawn(root.path());
	let _ = client.send(
		"tools/call",
		json!({
			"name": "write_file",
			"arguments": { "path": "append.txt", "content": "two", "mode": "append" }
		})
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "one\ntwo");
	let _ = client.send(
		"tools/call",
		json!({
			"name": "write_file",
			"arguments": { "path": "append.txt", "content": "zero", "mode": "prepend" }
		})
	);
	let current = std::fs::read_to_string(&file).expect("read file");
	assert_eq!(current, "zero\none\ntwo");
}

#[test]
fn write_file_scope_grant_ping_pong() {
	let base = tempfile::tempdir().expect("tempdir");
	let root_dir = base.path().join("root");
	let external_dir = base.path().join("external");
	std::fs::create_dir_all(&root_dir).expect("root dir");
	std::fs::create_dir_all(&external_dir).expect("external dir");
	let external_file = external_dir.join("data.txt");
	write_text(&external_file, "before");
	let mut client = RpcClient::spawn(&root_dir);
	let resp = client.send(
		"tools/call",
		json!({
			"name": "write_file",
			"arguments": { "path": "../external/data.txt", "content": "after", "mode": "overwrite" }
		})
	);
	let meta = resp.get("result")
		.and_then(|result| result.get("_meta"))
		.expect("meta");
	let scopes = meta.get("requested_scopes")
		.and_then(Value::as_array)
		.expect("requested_scopes");
	let scope = scopes[0].as_str()
		.expect("scope string")
		.to_string();
	let _ = client.send(
		"tools/call",
		json!({
			"name": "write_file",
			"arguments": { "path": "../external/data.txt", "content": "after", "mode": "overwrite" },
			"_meta": { "allowed_scopes": [scope] }
		})
	);
	let current = std::fs::read_to_string(&external_file).expect("read file");
	assert_eq!(current, "after");
}

#[test]
fn list_roots_includes_allowed_scopes() {
	let base = tempfile::tempdir().expect("tempdir");
	let root_dir = base.path().join("root");
	let external_dir = base.path().join("external");
	std::fs::create_dir_all(&root_dir).expect("root dir");
	std::fs::create_dir_all(&external_dir).expect("external dir");
	let mut client = RpcClient::spawn(&root_dir);
	let resp = client.send("tools/call", json!({
		"name": "list_roots",
		"arguments": {}
	}));
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	let roots = structured.get("roots")
		.and_then(Value::as_array)
		.expect("roots");
	let default_root = root_dir.to_string_lossy().to_string();
	let default_entry = roots.iter()
		.find(|item| item.get("path").and_then(Value::as_str) == Some(&default_root))
		.expect("default root entry");
	assert_eq!(
		default_entry.get("default").and_then(Value::as_bool),
		Some(true)
	);
	let granted_scope = format!("read:file:{}", external_dir.to_string_lossy());
	let resp = client.send(
		"tools/call",
		json!({
			"name": "list_roots",
			"arguments": {},
			"_meta": { "allowed_scopes": [granted_scope] }
		})
	);
	let result = resp.get("result").expect("result");
	let structured = result.get("structuredContent").expect("structured");
	let roots = structured.get("roots")
		.and_then(Value::as_array)
		.expect("roots");
	let external_entry = roots.iter()
		.find(
			|item| {
				item.get("path").and_then(Value::as_str) == Some(external_dir.to_string_lossy().as_ref())
			})
		.expect("external root entry");
	assert_eq!(
		external_entry.get("default").and_then(Value::as_bool),
		Some(false)
	);
}

#[test]
fn move_file_and_delete_directory() {
	let root = tempfile::tempdir().expect("tempdir");
	let dir = root.path().join("src");
	let nested = dir.join("nested");
	std::fs::create_dir_all(&nested).expect("nested dir");
	write_text(&nested.join("file.txt"), "data");
	let mut client = RpcClient::spawn(root.path());
	let _ = client.send("tools/call", json!({
		"name": "move_file",
		"arguments": { "from": "src", "to": "dst" }
	}));
	assert!(root.path().join("dst").exists());
	assert!(root.path().join("dst/nested/file.txt").exists());
	let _ = client.send("tools/call", json!({
		"name": "delete_file",
		"arguments": { "paths": ["dst"] }
	}));
	assert!(!root.path().join("dst").exists());
}

#[test]
fn move_file_target_exists_errors() {
	let root = tempfile::tempdir().expect("tempdir");
	write_text(&root.path().join("from.txt"), "from");
	write_text(&root.path().join("to.txt"), "to");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send("tools/call", json!({
		"name": "move_file",
		"arguments": { "from": "from.txt", "to": "to.txt" }
	}));
	let result = resp.get("result").expect("result");
	assert_eq!(result.get("isError").and_then(Value::as_bool), Some(true));
	let code = result.get("structuredContent")
		.and_then(|s| s.get("code"))
		.and_then(Value::as_str);
	assert_eq!(code, Some("TARGET_EXISTS"));
}

#[test]
fn move_file_scope_grant_ping_pong() {
	let base = tempfile::tempdir().expect("tempdir");
	let root_dir = base.path().join("root");
	let external_dir = base.path().join("external");
	std::fs::create_dir_all(&root_dir).expect("root dir");
	std::fs::create_dir_all(&external_dir).expect("external dir");
	write_text(&external_dir.join("from.txt"), "from");
	let mut client = RpcClient::spawn(&root_dir);
	let resp = client.send(
		"tools/call",
		json!({
			"name": "move_file",
			"arguments": { "from": "../external/from.txt", "to": "../external/to.txt" }
		})
	);
	let meta = resp.get("result")
		.and_then(|result| result.get("_meta"))
		.expect("meta");
	let scopes = meta.get("requested_scopes")
		.and_then(Value::as_array)
		.expect("requested_scopes");
	let scope = scopes[0].as_str()
		.expect("scope string")
		.to_string();
	let _ = client.send(
		"tools/call",
		json!({
			"name": "move_file",
			"arguments": { "from": "../external/from.txt", "to": "../external/to.txt" },
			"_meta": { "allowed_scopes": [scope] }
		})
	);
	assert!(!external_dir.join("from.txt").exists());
	assert!(external_dir.join("to.txt").exists());
}

#[test]
fn delete_file_partial_failure_reports_per_path_results() {
	let root = tempfile::tempdir().expect("tempdir");
	write_text(&root.path().join("keep.txt"), "data");
	let mut client = RpcClient::spawn(root.path());
	let resp = client.send("tools/call", json!({
		"name": "delete_file",
		"arguments": { "paths": ["keep.txt", "missing.txt"] }
	}));
	let result = resp.get("result").expect("result");
	assert_eq!(result.get("isError").and_then(Value::as_bool), Some(true));
	let structured = result.get("structuredContent").expect("structuredContent");
	assert_eq!(structured.get("code").and_then(Value::as_str), Some("PARTIAL_DELETE_FAILED"));
	assert_eq!(structured.get("deleted_count").and_then(Value::as_u64), Some(1));
	assert_eq!(structured.get("failed_count").and_then(Value::as_u64), Some(1));
	let results = structured.get("results")
		.and_then(Value::as_array)
		.expect("results");
	assert_eq!(results.len(), 2);
	assert_eq!(results[0].get("path").and_then(Value::as_str), Some("keep.txt"));
	assert_eq!(results[0].get("status").and_then(Value::as_str), Some("deleted"));
	assert_eq!(results[1].get("path").and_then(Value::as_str), Some("missing.txt"));
	assert_eq!(results[1].get("status").and_then(Value::as_str), Some("failed"));
	assert!(!root.path().join("keep.txt").exists());
}

#[test]
fn delete_file_scope_grant_ping_pong() {
	let base = tempfile::tempdir().expect("tempdir");
	let root_dir = base.path().join("root");
	let external_dir = base.path().join("external");
	std::fs::create_dir_all(&root_dir).expect("root dir");
	std::fs::create_dir_all(&external_dir).expect("external dir");
	write_text(&external_dir.join("delete.txt"), "data");
	let mut client = RpcClient::spawn(&root_dir);
	let resp = client.send("tools/call", json!({
		"name": "delete_file",
		"arguments": { "paths": ["../external/delete.txt"] }
	}));
	let result = resp.get("result").expect("result");
	assert_eq!(result.get("isError").and_then(Value::as_bool), Some(true));
	let meta = result.get("_meta").expect("meta");
	let scopes = meta.get("requested_scopes")
		.and_then(Value::as_array)
		.expect("requested_scopes");
	let scope = scopes[0].as_str()
		.expect("scope string")
		.to_string();
	let _ = client.send(
		"tools/call",
		json!({
			"name": "delete_file",
			"arguments": { "paths": ["../external/delete.txt"] },
			"_meta": { "allowed_scopes": [scope] }
		})
	);
	assert!(!external_dir.join("delete.txt").exists());
}

#[test]
fn configurable_image_limits() {
	let root = tempfile::tempdir().unwrap();
	let gif = [b"GIF89a".as_slice(), &[1, 0, 1, 0, 0, 0, 0], &[0x3b]].concat();
	assert_eq!(gif.len(), 14);
	std::fs::write(root.path().join("one.gif"), &gif).unwrap();
	std::fs::write(root.path().join("two.gif"), &gif).unwrap();
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_IMAGE_MAX_BYTES", "14"), ("MCP_IMAGE_BATCH_MAX_BYTES", "14")]);
	let single = client.send("tools/call", json!({"name":"read_file","arguments":{"path":"one.gif"}}));
	assert_eq!(single["result"]["structuredContent"]["type"], "image");
	let batch = client.send("tools/call", json!({"name":"read_multiple_files","arguments":{"paths":[{"path":"one.gif"},{"path":"two.gif"}]}}));
	let files = batch["result"]["structuredContent"]["files"].as_array().unwrap();
	assert_eq!(files[0]["type"], "image");
	assert_eq!(files[1]["code"], "IMAGE_TOO_LARGE");
	assert!(files[1]["message"].as_str().unwrap().contains("0 bytes batch remaining"));
	let config = root.path().join("config.json");
	std::fs::write(&config, r#"{"image_max_bytes":13,"image_batch_max_bytes":28}"#).unwrap();
	let mut configured = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
	configured.arg("--root").arg(root.path()).arg("--config").arg(&config).arg("--image-max-bytes").arg("20");
	let mut process = configured.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
	let mut input = process.stdin.take().unwrap();
	writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"one.gif"}}})).unwrap();
	drop(input);
	let output = process.wait_with_output().unwrap();
	let response: Value = serde_json::from_slice(output.stdout.split(|b| *b == b'\n').find(|line| line.starts_with(b"{" )).unwrap()).unwrap();
	assert!(response["result"]["structuredContent"]["message"].as_str().unwrap().contains("13 bytes per-image configured"));
}

#[test]
fn invalid_image_limit_settings() {
	let root = tempfile::tempdir().unwrap();
	let binary = env!("CARGO_BIN_EXE_mcp-fs");
	for key in ["MCP_IMAGE_MAX_BYTES", "MCP_IMAGE_BATCH_MAX_BYTES"] {
		for value in ["0", "-1", "invalid"] {
			let output = Command::new(binary).arg("--root").arg(root.path()).env(key, value).output().unwrap();
			assert!(!output.status.success(), "{key}={value}");
		}
	}
	for key in ["image_max_bytes", "image_batch_max_bytes"] {
		for value in [json!(0), Value::Null, json!(-1), json!("12")] {
			let file = root.path().join("config.json");
			std::fs::write(&file, json!({key: value}).to_string()).unwrap();
			let output = Command::new(binary).arg("--root").arg(root.path()).arg("--config").arg(&file).output().unwrap();
			assert!(!output.status.success(), "{key}");
		}
	}
	for option in ["--image-max-bytes", "--image-batch-max-bytes"] {
		let output = Command::new(binary).arg("--root").arg(root.path()).arg(option).arg("0").output().unwrap();
		assert!(!output.status.success(), "{option}");
	}
}

#[test]
fn media_blocks_and_mixed_batch() {
	let root = tempfile::tempdir().unwrap();
	let samples: [(&str, &[u8], &str, &str); 6] = [
		("tone #1.mp3", b"ID3\x04\0\0\0\0\0\0payload", "audio", "audio/mpeg"),
		("tone.ogg", b"OggS\0payloadOpusHead", "audio", "audio/ogg"),
		("tone.flac", b"fLaCpayload", "audio", "audio/flac"),
		("tone.wav", b"RIFF\x0c\0\0\0WAVEpayload", "audio", "audio/wav"),
		("film #1.mp4", b"\0\0\0\x18ftypisom\0\0\0\0payload", "video", "video/mp4"),
		("report #1.pdf", b"%PDF-1.7\npayload", "pdf", "application/pdf")
	];
	for (name, bytes, _, _) in samples { std::fs::write(root.path().join(name), bytes).unwrap(); }
	write_text(&root.path().join("note.txt"), "hello");
	let mut client = RpcClient::spawn(root.path());
	for (name, bytes, kind, mime) in samples {
		let response = client.send("tools/call", json!({"name":"read_file","arguments":{"path":name}}));
		let result = &response["result"];
		let entry = &result["structuredContent"];
		assert_eq!(entry["type"], kind);
		assert_eq!(entry["mimeType"], mime);
		assert_eq!(STANDARD.decode(entry["content"].as_str().unwrap()).unwrap(), bytes);
		assert!(entry.get("count").is_none());
		let blocks = result["content"].as_array().unwrap();
		assert!(blocks[0]["text"].as_str().unwrap().contains(name));
		assert!(!blocks[0]["text"].as_str().unwrap().contains(entry["content"].as_str().unwrap()));
		if kind == "audio" {
			assert_eq!(blocks[1]["type"], "audio");
			assert_eq!(blocks[1]["data"], entry["content"]);
			assert_eq!(blocks[1]["mimeType"], mime);
		}
		else {
			assert_eq!(blocks[1]["type"], "resource");
			assert_eq!(blocks[1]["resource"]["blob"], entry["content"]);
			assert_eq!(blocks[1]["resource"]["mimeType"], mime);
			assert_eq!(blocks[1]["resource"]["uri"], entry["uri"]);
			assert!(entry["uri"].as_str().unwrap().ends_with(&name.replace(' ', "%20").replace('#', "%23")));
		}
	}
	let paths: Vec<Value> = ["note.txt", "tone #1.mp3", "film #1.mp4", "report #1.pdf", "missing.txt"].iter().map(|name| json!({"path":name})).collect();
	let response = client.send("tools/call", json!({"name":"read_multiple_files","arguments":{"paths":paths}}));
	let result = &response["result"];
	let files = result["structuredContent"]["files"].as_array().unwrap();
	assert_eq!(files.iter().map(|entry| entry["path"].as_str().unwrap()).collect::<Vec<_>>(), ["note.txt", "tone #1.mp3", "film #1.mp4", "report #1.pdf", "missing.txt"]);
	assert_eq!(files[4]["code"], "FILE_NOT_FOUND");
	let blocks = result["content"].as_array().unwrap();
	assert_eq!(blocks.iter().map(|block| block["type"].as_str().unwrap()).collect::<Vec<_>>(), ["text", "text", "audio", "text", "resource", "text", "resource", "text"]);
	assert_eq!(blocks[2]["data"], files[1]["content"]);
	assert_eq!(blocks[4]["resource"]["blob"], files[2]["content"]);
	assert_eq!(blocks[6]["resource"]["blob"], files[3]["content"]);
}

#[test]
fn media_limits_line_policy_and_unknown_binary() {
	let root = tempfile::tempdir().unwrap();
	std::fs::write(root.path().join("a.mp3"), b"ID3payload").unwrap();
	std::fs::write(root.path().join("b.mp3"), b"ID3payload").unwrap();
	std::fs::write(root.path().join("a.mp4"), b"\0\0\0\x18ftypisom\0\0\0\0payload").unwrap();
	std::fs::write(root.path().join("a.pdf"), b"%PDF-1.7\npayload").unwrap();
	std::fs::write(root.path().join("unknown.bin"), b"\0\xff\0\xff").unwrap();
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_AUDIO_MAX_BYTES", "10"), ("MCP_AUDIO_BATCH_MAX_BYTES", "10"), ("MCP_VIDEO_MAX_BYTES", "16"), ("MCP_PDF_MAX_BYTES", "8")]);
	for path in ["a.mp3", "a.mp4", "a.pdf"] {
		let response = client.send("tools/call", json!({"name":"read_file","arguments":{"path":path,"limit":1}}));
		assert!(response["result"]["structuredContent"]["message"].as_str().unwrap().contains("line selection"));
	}
	for path in ["a.mp4", "a.pdf", "unknown.bin"] {
		let response = client.send("tools/call", json!({"name":"read_file","arguments":{"path":path}}));
		assert_eq!(response["result"]["isError"], true);
	}
	let response = client.send("tools/call", json!({"name":"read_multiple_files","arguments":{"paths":[{"path":"a.mp3"},{"path":"b.mp3"},{"path":"a.mp4"},{"path":"a.pdf"},{"path":"unknown.bin"}]}}));
	let files = response["result"]["structuredContent"]["files"].as_array().unwrap();
	assert_eq!(files[0]["type"], "audio");
	assert_eq!(files[1]["code"], "MEDIA_TOO_LARGE");
	assert_eq!(files[2]["code"], "MEDIA_TOO_LARGE");
	assert_eq!(files[3]["code"], "MEDIA_TOO_LARGE");
	assert_eq!(files[4]["code"], "UNSUPPORTED_MEDIA");
}

#[test]
fn media_config_sources_and_schema() {
	let root = tempfile::tempdir().unwrap();
	let audio = b"ID3payload";
	std::fs::write(root.path().join("tone.mp3"), audio).unwrap();
	let config = root.path().join("config.json");
	std::fs::write(&config, r#"{"audio_max_bytes":9,"audio_batch_max_bytes":9,"video_max_bytes":16,"video_batch_max_bytes":16,"pdf_max_bytes":8,"pdf_batch_max_bytes":8}"#).unwrap();
	let mut command = Command::new(env!("CARGO_BIN_EXE_mcp-fs"));
	let mut process = command.arg("--root").arg(root.path()).arg("--config").arg(&config).arg("--audio-max-bytes").arg("30").env("MCP_AUDIO_MAX_BYTES", "20").stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
	let mut input = process.stdin.take().unwrap();
	writeln!(input, "{}", json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"read_file","arguments":{"path":"tone.mp3"}}})).unwrap();
	drop(input);
	let output = process.wait_with_output().unwrap();
	let response: Value = serde_json::from_slice(output.stdout.split(|b| *b == b'\n').find(|line| line.starts_with(b"{")).unwrap()).unwrap();
	assert!(response["result"]["structuredContent"]["message"].as_str().unwrap().contains("9 bytes per-file configured"));
	let mut client = RpcClient::spawn(root.path());
	let init = client.send("initialize", json!({"capabilities":{"experimental":{"configuration":{"audio_max_bytes":9,"audio_batch_max_bytes":9,"video_max_bytes":16,"video_batch_max_bytes":16,"pdf_max_bytes":8,"pdf_batch_max_bytes":8}}}}));
	for kind in ["audio", "video", "pdf"] {
		for key in [format!("{kind}_max_bytes"), format!("{kind}_batch_max_bytes")] {
			assert_eq!(init["result"]["configSchema"]["properties"][&key]["minimum"], 1);
		}
	}
	let response = client.send("tools/call", json!({"name":"read_file","arguments":{"path":"tone.mp3"}}));
	assert!(response["result"]["structuredContent"]["message"].as_str().unwrap().contains("9 bytes per-file configured"));
	for key in ["audio_max_bytes", "audio_batch_max_bytes", "video_max_bytes", "video_batch_max_bytes", "pdf_max_bytes", "pdf_batch_max_bytes"] {
		for value in [json!(0), Value::Null] {
			std::fs::write(&config, json!({key: value}).to_string()).unwrap();
			let output = Command::new(env!("CARGO_BIN_EXE_mcp-fs")).arg("--root").arg(root.path()).arg("--config").arg(&config).output().unwrap();
			assert!(!output.status.success(), "{key}");
		}
	}
}

fn download_listener() -> std::net::TcpListener {
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	listener.set_nonblocking(true).unwrap();
	listener
}

fn download_exchange(
	listener: &std::net::TcpListener,
	respond: impl FnOnce(String, &mut std::net::TcpStream),
) {
	use std::time::{Duration, Instant};
	let deadline = Instant::now() + Duration::from_secs(10);
	let mut stream = loop {
		match listener.accept() {
			Ok((stream, _)) => break stream,
			Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
				assert!(
					Instant::now() < deadline,
					"fixture timed out waiting for connection: {err}"
				);
				std::thread::sleep(Duration::from_millis(5));
			}
			Err(err) => panic!("fixture accept: {err}"),
		}
	};
	stream.set_nonblocking(false).unwrap();
	stream
		.set_read_timeout(Some(Duration::from_secs(5)))
		.unwrap();
	stream
		.set_write_timeout(Some(Duration::from_secs(5)))
		.unwrap();
	let mut request = String::new();
	let mut reader = BufReader::new(&stream);
	loop {
		let start = request.len();
		assert_ne!(reader.read_line(&mut request).unwrap(), 0);
		if &request[start..] == "\r\n" {
			break;
		}
	}
	respond(request, &mut stream);
}

fn download_call(client: &mut RpcClient, args: Value, meta: Value) -> Value {
	client.send(
		"tools/call",
		json!({"name": "download_file", "arguments": args, "_meta": meta}),
	)
}

const DOWNLOAD_OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/pdf\r\nContent-Length: 3\r\nConnection: close\r\n\r\npdf";

#[test]
fn download_file_discovery_and_policy_precedence() {
	let root = tempfile::tempdir().unwrap();
	let fixture = download_listener();
	let addr = fixture.local_addr().unwrap();
	let args = json!({"url": format!("http://localhost:{}/report.pdf?secret=not-in-errors", addr.port()), "destination_dir": "."});
	let mut client =
		RpcClient::spawn_with_env(root.path(), &[("HTTP_PROXY", &format!("http://{addr}"))]);
	let init = client.send("initialize", json!({}));
	assert_eq!(
		init["result"]["capabilities"]["experimental"]["policy"]["enabled"],
		true
	);
	let properties = &init["result"]["configSchema"]["properties"];
	let schema = &properties["allow_local_http_urls"];
	assert_eq!(
		(
			schema["type"].as_str(),
			schema["default"].as_bool(),
			schema["scope"].as_str()
		),
		(Some("boolean"), Some(false), Some("any"))
	);
	let tools = client.send("tools/list", json!({}));
	let tool = tools["result"]["tools"]
		.as_array()
		.unwrap()
		.iter()
		.find(|tool| tool["name"] == "download_file")
		.unwrap();
	assert_eq!(tool["annotations"]["scopes"], json!(["download:file"]));
	assert!(tool["inputSchema"]["properties"]
		.get("allow_local_http_urls")
		.is_none());
	for (key, min, default) in [
		("download_max_bytes", 1, 67_108_864),
		("download_timeout_seconds", 1, 60),
		("download_max_redirects", 0, 5),
	] {
		assert_eq!(properties[key]["type"], "integer");
		assert_eq!(properties[key]["scope"], "any");
		assert_eq!(properties[key]["audience"], "human");
		assert_eq!(properties[key]["minimum"], min);
		assert_eq!(properties[key]["default"], default);
		assert!(tool["inputSchema"]["properties"].get(key).is_none());
	}
	let deny = |client: &mut RpcClient, meta| {
		let denied = download_call(client, args.clone(), meta);
		assert_eq!(denied["result"]["isError"], true, "{denied}");
		assert!(denied.to_string().contains("not public"));
		assert!(!denied.to_string().contains("not-in-errors"));
	};
	deny(&mut client, json!({"allowed_scopes": ["download:file"]}));
	for value in [Value::Null, json!("true"), json!(1)] {
		assert_eq!(
			download_call(
				&mut client,
				args.clone(),
				json!({"policy":{"allow_local_http_urls":value}})
			)["error"]["code"],
			-32602
		);
	}
	assert_eq!(
		fixture.accept().unwrap_err().kind(),
		std::io::ErrorKind::WouldBlock
	);
	let server = std::thread::spawn(move || {
		for _ in 0..3 {
			download_exchange(&fixture, |request, stream| {
				assert!(
					request.starts_with("GET /report.pdf?")
						&& request
							.to_ascii_lowercase()
							.contains("\r\nhost: localhost:")
				);
				stream.write_all(DOWNLOAD_OK).unwrap();
			});
		}
		assert_eq!(
			fixture.accept().unwrap_err().kind(),
			std::io::ErrorKind::WouldBlock
		);
	});
	let result = download_call(
		&mut client,
		args.clone(),
		json!({"policy":{"allow_local_http_urls":true},"denied_scopes":["download:file"]}),
	);
	let content = &result["result"]["structuredContent"];
	assert_eq!(content["filename"], "report.pdf", "{result}");
	assert_eq!(
		content["path"],
		json!(root.path().canonicalize().unwrap().join("report.pdf"))
	);
	assert_eq!(content["bytes_written"], 3);
	assert_eq!(content["content_type"], "application/pdf");
	assert_eq!(
		std::fs::read(root.path().join("report.pdf")).unwrap(),
		b"pdf"
	);
	deny(&mut client, json!({}));
	let config = root.path().join("config.json");
	write_text(&config, r#"{"allow_local_http_urls":true}"#);
	let mut client =
		RpcClient::spawn_with_env(root.path(), &[("MCP_CONFIG", config.to_str().unwrap())]);
	assert_eq!(
		download_call(&mut client, args.clone(), json!({}))["result"]["structuredContent"]
			["filename"],
		"report (1).pdf"
	);
	deny(
		&mut client,
		json!({"policy":{"allow_local_http_urls":false}}),
	);
	assert_eq!(
		download_call(&mut client, args.clone(), json!({"policy":{}}))["result"]
			["structuredContent"]["filename"],
		"report (2).pdf"
	);
	client.send(
		"initialize",
		json!({"capabilities":{"experimental":{"configuration":{"allow_local_http_urls":false}}}}),
	);
	deny(&mut client, json!({}));
	server.join().unwrap();
}

#[test]
fn download_file_redirects_headers_and_filenames() {
	let root = tempfile::tempdir().unwrap();
	let start = download_listener();
	let final_site = download_listener();
	let target = final_site.local_addr().unwrap();
	let origin = start.local_addr().unwrap();
	let server = std::thread::spawn(move || {
		download_exchange(&start, |request, stream| {
			assert!(
				request.starts_with("GET /start ")
					&& request
						.to_ascii_lowercase()
						.contains("\r\nx-fixture: safe\r\n")
			);
			write!(stream, "HTTP/1.1 302 Found\r\nLocation: /same-origin\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
		});
		download_exchange(&start, |request, stream| {
			assert!(
				request.starts_with("GET /same-origin ")
					&& request
						.to_ascii_lowercase()
						.contains("\r\nx-fixture: safe\r\n")
			);
			write!(stream, "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target}/report%20final.pdf?ignore=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
		});
		download_exchange(&final_site, |request, stream| {
			assert!(
				request.starts_with("GET /report%20final.pdf?ignore=1 ")
					&& !request.to_ascii_lowercase().contains("x-fixture")
			);
			stream.write_all(DOWNLOAD_OK).unwrap();
		});
		for _ in 0..3 {
			download_exchange(&start, |_, stream| stream.write_all(DOWNLOAD_OK).unwrap());
		}
	});
	let mut client = RpcClient::spawn(root.path());
	let meta = json!({"policy":{"allow_local_http_urls":true}});
	let base = format!("http://{origin}");
	let first = download_call(
		&mut client,
		json!({"url":format!("{base}/start"),"destination_dir":".","headers":{"X-Fixture":"safe"}}),
		meta.clone(),
	);
	assert_eq!(
		first["result"]["structuredContent"]["filename"], "report final.pdf",
		"{first}"
	);
	for (path, filename, expected) in [
		("/", None, "unnamed"),
		("/%2Fescape", None, "unnamed (1)"),
		("/other.pdf", Some("explicit.pdf"), "explicit.pdf"),
	] {
		let mut args = json!({"url":format!("{base}{path}"),"destination_dir":"."});
		if let Some(filename) = filename {
			args["filename"] = json!(filename);
		}
		let result = download_call(&mut client, args, meta.clone());
		assert_eq!(
			result["result"]["structuredContent"]["filename"], expected,
			"{result}"
		);
	}
	server.join().unwrap();
}

#[test]
fn download_file_rejects_unsafe_requests_without_dialing() {
	let root = tempfile::tempdir().unwrap();
	let fixture = download_listener();
	let addr = fixture.local_addr().unwrap();
	let args = json!({"url":format!("http://{addr}/report.pdf"),"destination_dir":"."});
	let mut client = RpcClient::spawn(root.path());
	let meta = json!({"policy":{"allow_local_http_urls":true}});
	for (key, value) in [
		("url", json!("file:///tmp/not-a-download")),
		("url", json!(format!("http://user:secret@{addr}/"))),
		("url", json!(format!("http:////{addr}/"))),
		("filename", json!("../escape")),
		("filename", json!("dir\\file")),
		("filename", json!("NUL.txt")),
		("headers", json!({"Host":"example.invalid"})),
		("headers", json!({"X-Test":"value\r\nextra: secret"})),
		("headers", json!({"Authorization":"Bearer secret"})),
		("headers", json!({"X-Api-Key":"secret"})),
		("allow_local_http_urls", json!(true)),
		("download_max_bytes", json!(1)),
		("download_timeout_seconds", json!(1)),
		("download_max_redirects", json!(0)),
	] {
		let mut rejected = args.clone();
		rejected[key] = value;
		let result = download_call(&mut client, rejected, meta.clone());
		assert_eq!(result["result"]["isError"], true, "{result}");
		assert!(!result.to_string().contains("secret"), "{result}");
	}
	assert_eq!(
		fixture.accept().unwrap_err().kind(),
		std::io::ErrorKind::WouldBlock
	);
	assert_eq!(root.path().read_dir().unwrap().count(), 0);
}

#[test]
fn download_file_failed_transfer_cleans_up() {
	let root = tempfile::tempdir().unwrap();
	let fixture = download_listener();
	let address = fixture.local_addr().unwrap();
	let server = std::thread::spawn(move || {
		for reply in [
			"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nshort",
			"HTTP/1.1 200 OK\r\nContent-Length: 67108865\r\nConnection: close\r\n\r\n",
			"HTTP/1.1 302 Found\r\nLocation: file:///not-allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
		] {
			download_exchange(&fixture, |_, stream| stream.write_all(reply.as_bytes()).unwrap());
		}
	});
	let mut client = RpcClient::spawn(root.path());
	for message in ["failed to read download body", "download exceeds byte limit", "an absolute HTTP(S) URL is required"] {
		let failed = download_call(
			&mut client,
			json!({"url":format!("http://{address}/report.pdf"),"destination_dir":"."}),
			json!({"policy":{"allow_local_http_urls":true}}),
		);
		assert_eq!(failed["result"]["isError"], true, "{failed}");
		assert!(failed.to_string().contains(message), "{failed}");
		assert_eq!(root.path().read_dir().unwrap().count(), 0);
	}
	server.join().unwrap();
}

#[test]
fn download_file_concurrent_collision_does_not_replace() {
	let root = tempfile::tempdir().unwrap();
	write_text(&root.path().join("report.pdf"), "existing");
	let fixture = download_listener();
	let addr = fixture.local_addr().unwrap();
	let server = std::thread::spawn(move || {
		let mut streams = Vec::new();
		for _ in 0..2 {
			download_exchange(&fixture, |_, stream| {
				streams.push(stream.try_clone().unwrap())
			});
		}
		for mut stream in streams {
			stream.write_all(DOWNLOAD_OK).unwrap();
		}
	});
	let filenames = std::thread::scope(|scope| {
		let download = || {
			let mut client = RpcClient::spawn(root.path());
			let response = download_call(
				&mut client,
				json!({"url":format!("http://{addr}/report.pdf"),"destination_dir":"."}),
				json!({"policy":{"allow_local_http_urls":true}}),
			);
			response["result"]["structuredContent"]["filename"]
				.as_str()
				.unwrap_or_else(|| panic!("{response}"))
				.to_owned()
		};
		let a = scope.spawn(download);
		let b = scope.spawn(download);
		let mut names = [a.join().unwrap(), b.join().unwrap()];
		names.sort();
		names
	});
	server.join().unwrap();
	assert_eq!(filenames, ["report (1).pdf", "report (2).pdf"]);
	assert_eq!(
		std::fs::read(root.path().join("report.pdf")).unwrap(),
		b"existing"
	);
	for file in filenames {
		assert_eq!(std::fs::read(root.path().join(file)).unwrap(), b"pdf");
	}
	assert_eq!(root.path().read_dir().unwrap().count(), 3);
}

#[test]
fn download_file_preserves_write_confinement_and_policy() {
	let owned = tempfile::tempdir().unwrap();
	let root = owned.path().join("root");
	let outside = owned.path().join("outside");
	for path in [
		root.join("readonly"),
		root.join("denied"),
		root.join("nested"),
		outside.clone(),
	] {
		std::fs::create_dir_all(path).unwrap();
	}
	let fixture = download_listener();
	let addr = fixture.local_addr().unwrap();
	let mut client = RpcClient::spawn(&root);
	let init = client.send(
		"initialize",
		json!({"capabilities":{"experimental":{"configuration":{
			"allow_escape":true,"allow_local_http_urls":true,"roots":[
				{"path": root, "default": true, "immutable": ["readonly", "blocked.pdf"], "deny": ["denied"]},
				{"path": root.join("nested")}
			]
		}}}}),
	);
	assert!(init.get("error").is_none(), "{init}");
	let call = |client: &mut RpcClient, dir: &Path, filename, meta| {
		let result = download_call(
			client,
			json!({"url":format!("http://{addr}/report.pdf"),"destination_dir":dir,"filename":filename}),
			meta,
		);
		assert_eq!(result["result"]["isError"], true, "{result}");
		assert!(result["result"]["_meta"].get("requested_scopes").is_none());
	};
	call(
		&mut client,
		&outside,
		"report.pdf",
		json!({"allowed_scopes":[format!("write:file:{}", outside.display())]}),
	);
	call(
		&mut client,
		Path::new("../outside"),
		"report.pdf",
		json!({}),
	);
	call(&mut client, Path::new("readonly"), "report.pdf", json!({}));
	call(&mut client, Path::new("denied"), "report.pdf", json!({}));
	call(&mut client, Path::new("."), "blocked.pdf", json!({}));
	call(
		&mut client,
		Path::new("nested"),
		"report.pdf",
		json!({"policy":{"roots":[{"path":root.join("nested"),"blocked":true}]}}),
	);
	call(
		&mut client,
		Path::new("."),
		"report.pdf",
		json!({"policy":{},"denied_scopes":[format!("write:file:{}",root.display())]}),
	);
	#[cfg(unix)]
	{
		std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
		call(&mut client, Path::new("link"), "report.pdf", json!({}));
	}
	assert_eq!(
		fixture.accept().unwrap_err().kind(),
		std::io::ErrorKind::WouldBlock
	);
	assert_eq!(outside.read_dir().unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn download_file_rejects_directory_swap_during_transfer() {
	let owned = tempfile::tempdir().unwrap();
	let root = owned.path().join("root");
	let dest = root.join("dest");
	let outside = owned.path().join("outside");
	std::fs::create_dir_all(&dest).unwrap();
	std::fs::create_dir(&outside).unwrap();
	let fixture = download_listener();
	let addr = fixture.local_addr().unwrap();
	let moved = root.join("moved");
	let mut client = RpcClient::spawn(&root);
	std::thread::scope(|scope| {
		let server = scope.spawn(|| {
			download_exchange(&fixture, |_, stream| {
				stream
					.write_all(
						b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\np",
					)
					.unwrap();
				let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
				while dest.read_dir().unwrap().count() == 0 {
					assert!(
						std::time::Instant::now() < deadline,
						"download did not stage"
					);
					std::thread::sleep(std::time::Duration::from_millis(5));
				}
				std::fs::rename(&dest, &moved).unwrap();
				std::os::unix::fs::symlink(&outside, &dest).unwrap();
				stream.write_all(b"df").unwrap();
			})
		});
		let result = download_call(
			&mut client,
			json!({"url":format!("http://{addr}/report.pdf"),"destination_dir":"dest"}),
			json!({"policy":{"allow_local_http_urls":true}}),
		);
		server.join().unwrap();
		assert_eq!(result["result"]["isError"], true, "{result}");
	});
	assert_eq!(outside.read_dir().unwrap().count(), 0);
	assert_eq!(moved.read_dir().unwrap().count(), 0);
}

#[test]
fn download_limits_reject_invalid_config_and_policy_values() {
	let root = tempfile::tempdir().unwrap();
	let config = root.path().join("config.json");
	let fixture = download_listener();
	let addr = fixture.local_addr().unwrap();
	let args = json!({"url":format!("http://{addr}/report.pdf"),"destination_dir":"."});
	let mut client = RpcClient::spawn(root.path());
	for (key, min, max) in [
		("download_max_bytes", 1, u64::MAX),
		("download_timeout_seconds", 1, u64::from(u32::MAX)),
		("download_max_redirects", 0, u64::MAX),
	] {
		let mut invalid = vec!["null", "true", "-1", "1.5", "1.0", "1e2", "\"1\"", "[]", "18446744073709551616"];
		if min == 1 {
			invalid.push("0");
		}
		if key == "download_timeout_seconds" {
			invalid.push("4294967296");
		}
		for raw in invalid {
			let config_json = format!(r#"{{"{key}":{raw}}}"#);
			write_text(&config, &config_json);
			let output = Command::new(env!("CARGO_BIN_EXE_mcp-fs"))
				.arg("--root").arg(root.path()).arg("--config").arg(&config)
				.env("MCP_OTEL_ENABLED", "false").output().unwrap();
			assert!(!output.status.success(), "{config_json}");
			assert!(String::from_utf8_lossy(&output.stderr).contains(key), "{output:?}");
			let value: Value = serde_json::from_str(&config_json).unwrap();
			let init = client.send("initialize", json!({"capabilities":{"experimental":{"configuration":value}}}));
			assert_eq!(init["error"]["code"], -32602, "{init}");
			assert!(init["error"]["message"].as_str().unwrap().contains(key), "{init}");
			let mut policy = value;
			policy["allow_local_http_urls"] = json!(true);
			let failed = download_call(&mut client, args.clone(), json!({"policy":policy}));
			assert_eq!(failed["error"]["code"], -32602, "{failed}");
			assert!(failed["error"]["message"].as_str().unwrap().contains(key), "{failed}");
		}
		for value in [min, max] {
			let init = client.send("initialize", json!({"capabilities":{"experimental":{"configuration":{key:value}}}}));
			assert!(init.get("result").is_some(), "{init}");
			assert_eq!(init["result"]["configSchema"]["properties"][key]["maximum"], max);
		}
	}
	assert_eq!(fixture.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
}

#[test]
fn download_byte_limit_config_initialize_and_policy() {
	let root = tempfile::tempdir().unwrap();
	let config = tempfile::tempdir().unwrap();
	let path = config.path().join("config.json");
	write_text(&path, r#"{"allow_local_http_urls":true,"download_max_bytes":2}"#);
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_CONFIG", path.to_str().unwrap())]);
	let fixture = download_listener();
	let addr = fixture.local_addr().unwrap();
	let args = json!({"url":format!("http://{addr}/report.pdf"),"destination_dir":"."});
	let server = std::thread::spawn(move || {
		download_exchange(&fixture, |_, stream| stream.write_all(DOWNLOAD_OK).unwrap());
		for _ in 0..4 {
			download_exchange(&fixture, |_, stream| {
				stream.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n2\r\npd\r\n1\r\nf\r\n0\r\n\r\n").unwrap();
			});
		}
	});
	let rejected = |response: Value, files| {
		assert_eq!(response["result"]["isError"], true, "{response}");
		assert!(response.to_string().contains("download exceeds byte limit"), "{response}");
		assert_eq!(root.path().read_dir().unwrap().count(), files);
	};
	rejected(download_call(&mut client, args.clone(), json!({})), 0);
	rejected(download_call(&mut client, args.clone(), json!({"policy":{}})), 0);
	let result = download_call(&mut client, args.clone(), json!({"policy":{"download_max_bytes":3}}));
	assert_eq!(result["result"]["structuredContent"]["bytes_written"], 3, "{result}");
	assert_eq!(std::fs::read(root.path().join("report.pdf")).unwrap(), b"pdf");
	let init = client.send("initialize", json!({"capabilities":{"experimental":{"configuration":{"download_max_bytes":3}}}}));
	assert!(init.get("result").is_some(), "{init}");
	rejected(download_call(&mut client, args.clone(), json!({"policy":{"download_max_bytes":2}})), 1);
	let result = download_call(&mut client, args, json!({}));
	assert_eq!(result["result"]["structuredContent"]["bytes_written"], 3, "{result}");
	assert_eq!(std::fs::read(root.path().join("report (1).pdf")).unwrap(), b"pdf");
	server.join().unwrap();
}

#[test]
fn download_redirect_limit_counts_only_followed_hops() {
	let root = tempfile::tempdir().unwrap();
	let fixture = download_listener();
	let addr = fixture.local_addr().unwrap();
	let server = std::thread::spawn(move || {
		for (redirects, followed) in [(5, 5), (6, 5), (1, 0), (0, 0), (1, 1), (1, 0)] {
			for hop in 0..=followed {
				download_exchange(&fixture, |request, stream| {
					let left = redirects - hop;
					assert!(request.starts_with(&format!("GET /{left} ")), "{request}");
					if left == 0 {
						stream.write_all(DOWNLOAD_OK).unwrap();
					}
					else {
						write!(stream, "HTTP/1.1 302 Found\r\nLocation: /{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", left - 1).unwrap();
					}
				});
			}
		}
		assert_eq!(fixture.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
	});
	let mut client = RpcClient::spawn(root.path());
	let call = |client: &mut RpcClient, redirects, limit, success| {
		let mut policy = json!({"allow_local_http_urls":true});
		if let Some(limit) = limit {
			policy["download_max_redirects"] = json!(limit);
		}
		let result = download_call(client, json!({"url":format!("http://{addr}/{redirects}"),"destination_dir":"."}), json!({"policy":policy}));
		if success {
			assert_eq!(result["result"]["structuredContent"]["bytes_written"], 3, "{result}");
		}
		else {
			assert_eq!(result["result"]["isError"], true, "{result}");
			assert!(result.to_string().contains("too many download redirects"), "{result}");
		}
	};
	call(&mut client, 5, None, true);
	call(&mut client, 6, None, false);
	let init = client.send("initialize", json!({"capabilities":{"experimental":{"configuration":{"download_max_redirects":0}}}}));
	assert!(init.get("result").is_some(), "{init}");
	call(&mut client, 1, None, false);
	call(&mut client, 0, None, true);
	call(&mut client, 1, Some(1), true);
	call(&mut client, 1, None, false);
	assert_eq!(root.path().read_dir().unwrap().count(), 3);
	server.join().unwrap();
}

#[test]
fn download_timeout_covers_redirect_and_streaming_together() {
	use std::io::{ErrorKind, Read};
	use std::time::Duration;
	let root = tempfile::tempdir().unwrap();
	let config = tempfile::tempdir().unwrap();
	let path = config.path().join("config.json");
	write_text(&path, r#"{"allow_local_http_urls":true,"download_timeout_seconds":1}"#);
	let mut client = RpcClient::spawn_with_env(root.path(), &[("MCP_CONFIG", path.to_str().unwrap())]);
	let fixture = download_listener();
	let addr = fixture.local_addr().unwrap();
	let server = std::thread::spawn(move || {
		for times_out in [true, false] {
			download_exchange(&fixture, |request, stream| {
				assert!(request.starts_with("GET /start "));
				std::thread::sleep(Duration::from_millis(650));
				stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: /end\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
			});
			download_exchange(&fixture, |request, stream| {
				assert!(request.starts_with("GET /end "));
				stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\np").unwrap();
				stream.set_read_timeout(Some(Duration::from_millis(650))).unwrap();
				if times_out {
					assert_eq!(stream.read(&mut [0]).unwrap(), 0, "client did not close at its deadline");
				}
				else {
					let err = stream.read(&mut [0]).unwrap_err();
					assert!(matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut), "{err}");
					stream.write_all(b"df").unwrap();
				}
			});
		}
	});
	let args = json!({"url":format!("http://{addr}/start"),"destination_dir":"."});
	let failed = download_call(&mut client, args.clone(), json!({}));
	assert_eq!(failed["result"]["isError"], true, "{failed}");
	assert!(failed.to_string().contains("download timed out"), "{failed}");
	assert_eq!(root.path().read_dir().unwrap().count(), 0);
	let result = download_call(&mut client, args, json!({"policy":{"download_timeout_seconds":3}}));
	assert_eq!(result["result"]["structuredContent"]["bytes_written"], 3, "{result}");
	assert_eq!(std::fs::read(root.path().join("end")).unwrap(), b"pdf");
	server.join().unwrap();
}
