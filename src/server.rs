use crate::{download, fs};
use crate::protocol::{Request, Response};
use anyhow::{anyhow, Context, Result};
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use opentelemetry::global;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::WithExportConfig;
use opentelemetry_sdk::resource::Resource;
use opentelemetry_sdk::trace as sdktrace;
use opentelemetry_semantic_conventions::resource as semconv;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::{Component, Path, PathBuf};
use tokio::io::{self, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tracing::{info_span, warn, Span};
use tracing_opentelemetry::OpenTelemetryLayer;
use tracing_subscriber::filter::{LevelFilter, Targets};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[derive(Debug)]
struct ProtocolError {
	code: i64,
	message: String,
}

impl ProtocolError {
	fn new(code: i64, message: impl Into<String>) -> Self {
		Self {
			code,
			message: message.into()
		}
	}
}

impl std::fmt::Display for ProtocolError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.message)
	}
}

impl std::error::Error for ProtocolError {}

#[derive(Debug)]
struct RequestedScopeError {
	scopes: Vec<String>,
}

impl std::fmt::Display for RequestedScopeError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "path outside root")
	}
}

impl std::error::Error for RequestedScopeError {}

#[derive(Debug)]
struct DeniedScopeError;

impl std::fmt::Display for DeniedScopeError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "scope denied")
	}
}

impl std::error::Error for DeniedScopeError {}

const REVIEW_RESOURCE_URI: &str = "ui://review/index.html";

#[derive(Clone, Debug)]
pub struct RootConfig {
	pub path: PathBuf,
	pub path_canon: PathBuf,
	pub display: String,
	pub default: bool,
	pub immutable: Vec<String>,
	pub deny: Vec<String>,
	pub allow: Vec<String>,
	workspace_parent: Option<usize>,
}

#[derive(Clone, Debug)]
struct CallRoot {
	path: PathBuf,
	path_canon: PathBuf,
	display: String,
	default: bool,
	blocked: bool,
	policy_immutable: Vec<String>,
	deny: Vec<String>,
	policy_allow: Vec<String>,
	immutable_set: Option<GlobSet>,
	policy_immutable_set: Option<GlobSet>,
	deny_set: Option<GlobSet>,
	allow_set: Option<GlobSet>,
	policy_allow_set: Option<GlobSet>,
	workspace_parent: Option<usize>,
}

#[derive(Clone, Debug)]
struct CallConfig {
	roots: Vec<CallRoot>,
	canonical_policy_paths: bool,
	default_root: PathBuf,
	allow_escape: bool,
	allow_local_http_urls: bool,
	download_limits: download::Limits,
	policy_active: bool,
	denied_roots: Vec<PathBuf>,
	find_limit: Option<usize>,
	include_hidden: bool,
	search_max_bytes: Option<usize>,
	search_summary_top: Option<usize>,
	read_max_bytes: Option<usize>,
	read_max_line_bytes: Option<usize>,
	image_max_bytes: usize,
	image_batch_max_bytes: usize,
	pdf_max_bytes: usize,
	pdf_batch_max_bytes: usize,
	video_max_bytes: usize,
	video_batch_max_bytes: usize,
	audio_max_bytes: usize,
	audio_batch_max_bytes: usize,
	review_on_apply: bool,
	edit_ignore_whitespace: bool,
}

#[derive(Clone, Debug)]
pub struct Config {
	pub roots: Vec<RootConfig>,
	workspace_roots: Vec<RootConfig>,
	pub default_root: PathBuf,
	pub default_root_canon: PathBuf,
	pub allow_escape: bool,
	pub allow_local_http_urls: bool,
	download_limits: download::Limits,
	pub find_limit: Option<usize>,
	pub include_hidden: bool,
	pub search_max_bytes: Option<usize>,
	pub search_summary_top: Option<usize>,
	pub read_max_bytes: Option<usize>,
	pub read_max_line_bytes: Option<usize>,
	pub image_max_bytes: usize,
	pub image_batch_max_bytes: usize,
	pub pdf_max_bytes: usize,
	pub pdf_batch_max_bytes: usize,
	pub video_max_bytes: usize,
	pub video_batch_max_bytes: usize,
	pub audio_max_bytes: usize,
	pub audio_batch_max_bytes: usize,
	pub enable_binary_read_tools: bool,
	pub review_on_apply: bool,
	pub edit_ignore_whitespace: bool,
	pub otel_enabled: bool,
	pub otel_endpoint: String,
	pub otel_service_name: String,
	pub session_id: String,
}

#[derive(Clone, Debug)]
struct RootInput {
	path: String,
	default: Option<bool>,
	immutable: Vec<String>,
	deny: Vec<String>,
	allow: Vec<String>,
	blocked: Option<bool>,
}

pub fn load_config() -> Result<Config> {
	let mut root: Option<String> = None;
	let mut allow_escape = false;
	let mut find_limit: Option<usize> = Some(200);
	let include_hidden = false;
	let mut search_max_bytes: Option<usize> = Some(50 * 1024);
	let mut search_summary_top: Option<usize> = Some(20);
	let mut read_max_bytes: Option<usize> = Some(50 * 1024);
	let mut read_max_line_bytes: Option<usize> = Some(25 * 1024);
	let mut image_max_bytes = fs::IMAGE_MAX_BYTES;
	let mut image_batch_max_bytes = fs::IMAGE_BATCH_MAX_BYTES;
	let mut pdf_max_bytes = fs::PDF_MAX_BYTES;
	let mut pdf_batch_max_bytes = fs::PDF_BATCH_MAX_BYTES;
	let mut video_max_bytes = fs::VIDEO_MAX_BYTES;
	let mut video_batch_max_bytes = fs::VIDEO_BATCH_MAX_BYTES;
	let mut audio_max_bytes = fs::AUDIO_MAX_BYTES;
	let mut audio_batch_max_bytes = fs::AUDIO_BATCH_MAX_BYTES;
	let mut enable_binary_read_tools = false;
	let mut allowed_roots_raw: Vec<String> = Vec::new();
	let mut review_on_apply = true;
	let mut edit_ignore_whitespace = false;
	let mut otel_enabled = true;
	let mut otel_endpoint = String::from("http://127.0.0.1:4317");
	let mut otel_service_name = String::from("mcp-fs");
	let mut config_path: Option<String> = None;
	let mut print_schema = false;
	let mut args = std::env::args().skip(1);
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--root" => {
				let value = args.next().ok_or_else(|| anyhow!("--root requires a value"))?;
				root = Some(value);
			}
			"--allow-escape" => {
				allow_escape = true;
			}
			"--config" => {
				let value = args.next().ok_or_else(|| anyhow!("--config requires a value"))?;
				config_path = Some(value);
			}
			"--print-config-schema" => {
				print_schema = true;
			}
			"--find-limit" => {
				let value = args.next().ok_or_else(|| anyhow!("--find-limit requires a value"))?;
				find_limit = parse_find_limit(&value, "--find-limit")?;
			}
			"--search-max-bytes" => {
				let value = args.next().ok_or_else(|| anyhow!("--search-max-bytes requires a value"))?;
				search_max_bytes = parse_byte_limit(&value, "--search-max-bytes")?;
			}
			"--search-summary-top" => {
				let value = args.next().ok_or_else(|| anyhow!("--search-summary-top requires a value"))?;
				search_summary_top = parse_byte_limit(&value, "--search-summary-top")?;
			}
			"--read-max-bytes" => {
				let value = args.next().ok_or_else(|| anyhow!("--read-max-bytes requires a value"))?;
				read_max_bytes = parse_byte_limit(&value, "--read-max-bytes")?;
			}
			"--read-max-line-bytes" => {
				let value = args.next().ok_or_else(|| anyhow!("--read-max-line-bytes requires a value"))?;
				read_max_line_bytes = parse_byte_limit(&value, "--read-max-line-bytes")?;
			}
			"--image-max-bytes" => {
				let value = args.next().ok_or_else(|| anyhow!("--image-max-bytes requires a value"))?;
				image_max_bytes = parse_positive_limit(&value, "--image-max-bytes")?;
			}
			"--audio-max-bytes" => {
				audio_max_bytes = parse_positive_limit(&args.next().ok_or_else(|| anyhow!("--audio-max-bytes requires a value"))?, "--audio-max-bytes")?;
			}
			"--audio-batch-max-bytes" => {
				audio_batch_max_bytes = parse_positive_limit(&args.next().ok_or_else(|| anyhow!("--audio-batch-max-bytes requires a value"))?, "--audio-batch-max-bytes")?;
			}
			"--video-max-bytes" => {
				video_max_bytes = parse_positive_limit(&args.next().ok_or_else(|| anyhow!("--video-max-bytes requires a value"))?, "--video-max-bytes")?;
			}
			"--video-batch-max-bytes" => {
				video_batch_max_bytes = parse_positive_limit(&args.next().ok_or_else(|| anyhow!("--video-batch-max-bytes requires a value"))?, "--video-batch-max-bytes")?;
			}
			"--pdf-max-bytes" => {
				pdf_max_bytes = parse_positive_limit(&args.next().ok_or_else(|| anyhow!("--pdf-max-bytes requires a value"))?, "--pdf-max-bytes")?;
			}
			"--pdf-batch-max-bytes" => {
				pdf_batch_max_bytes = parse_positive_limit(&args.next().ok_or_else(|| anyhow!("--pdf-batch-max-bytes requires a value"))?, "--pdf-batch-max-bytes")?;
			}
			"--image-batch-max-bytes" => {
				let value = args.next().ok_or_else(|| anyhow!("--image-batch-max-bytes requires a value"))?;
				image_batch_max_bytes = parse_positive_limit(&value, "--image-batch-max-bytes")?;
			}
			"--enable-binary-read-tools" => {
				let value = args.next().ok_or_else(|| anyhow!("--enable-binary-read-tools requires a value"))?;
				enable_binary_read_tools = parse_bool(&value, "--enable-binary-read-tools")?;
			}
			"--allow-root" => {
				let value = args.next().ok_or_else(|| anyhow!("--allow-root requires a value"))?;
				if !value.trim().is_empty() {
					allowed_roots_raw.push(value);
				}
			}
			"--review-on-apply" => {
				let value = args.next().ok_or_else(|| anyhow!("--review-on-apply requires a value"))?;
				review_on_apply = parse_bool(&value, "--review-on-apply")?;
			}
			"--edit-ignore-whitespace" => {
				let value = args.next().ok_or_else(|| anyhow!("--edit-ignore-whitespace requires a value"))?;
				edit_ignore_whitespace = parse_bool(&value, "--edit-ignore-whitespace")?;
			}
			"--otel-enabled" => {
				let value = args.next().ok_or_else(|| anyhow!("--otel-enabled requires a value"))?;
				otel_enabled = parse_bool(&value, "--otel-enabled")?;
			}
			"--otel-endpoint" => {
				let value = args.next().ok_or_else(|| anyhow!("--otel-endpoint requires a value"))?;
				otel_endpoint = value;
			}
			"--otel-service-name" => {
				let value = args.next().ok_or_else(|| anyhow!("--otel-service-name requires a value"))?;
				otel_service_name = value;
			}
			_ => return Err(anyhow!("unknown argument: {}", arg)),
		}
	}
	if root.is_none() {
		if let Ok(env_root) = std::env::var("MCP_ROOT") {
			if !env_root.trim().is_empty() {
				root = Some(env_root);
			}
		}
	}
	if config_path.is_none() {
		if let Ok(env_config) = std::env::var("MCP_CONFIG") {
			if !env_config.trim().is_empty() {
				config_path = Some(env_config);
			}
		}
	}
	if !allow_escape {
		if let Ok(env_allow) = std::env::var("MCP_ALLOW_ESCAPE") {
			let value = env_allow.to_lowercase();
			allow_escape = value == "1" || value == "true" || value == "yes";
		}
	}
	if let Ok(env_limit) = std::env::var("MCP_FIND_LIMIT") {
		if !env_limit.trim().is_empty() {
			find_limit = parse_find_limit(&env_limit, "MCP_FIND_LIMIT")?;
		}
	}
	if let Ok(env_limit) = std::env::var("MCP_SEARCH_MAX_BYTES") {
		if !env_limit.trim().is_empty() {
			search_max_bytes = parse_byte_limit(&env_limit, "MCP_SEARCH_MAX_BYTES")?;
		}
	}
	if let Ok(env_limit) = std::env::var("MCP_SEARCH_SUMMARY_TOP") {
		if !env_limit.trim().is_empty() {
			search_summary_top = parse_byte_limit(&env_limit, "MCP_SEARCH_SUMMARY_TOP")?;
		}
	}
	if let Ok(env_limit) = std::env::var("MCP_READ_MAX_BYTES") {
		if !env_limit.trim().is_empty() {
			read_max_bytes = parse_byte_limit(&env_limit, "MCP_READ_MAX_BYTES")?;
		}
	}
	if let Ok(env_limit) = std::env::var("MCP_READ_MAX_LINE_BYTES") {
		if !env_limit.trim().is_empty() {
			read_max_line_bytes = parse_byte_limit(&env_limit, "MCP_READ_MAX_LINE_BYTES")?;
		}
	}
	if let Ok(env_limit) = std::env::var("MCP_IMAGE_MAX_BYTES") {
		if !env_limit.trim().is_empty() {
			image_max_bytes = parse_positive_limit(&env_limit, "MCP_IMAGE_MAX_BYTES")?;
		}
	}
	if let Ok(value) = std::env::var("MCP_AUDIO_MAX_BYTES") {
		if !value.trim().is_empty() { audio_max_bytes = parse_positive_limit(&value, "MCP_AUDIO_MAX_BYTES")?; }
	}
	if let Ok(value) = std::env::var("MCP_AUDIO_BATCH_MAX_BYTES") {
		if !value.trim().is_empty() { audio_batch_max_bytes = parse_positive_limit(&value, "MCP_AUDIO_BATCH_MAX_BYTES")?; }
	}
	if let Ok(value) = std::env::var("MCP_VIDEO_MAX_BYTES") {
		if !value.trim().is_empty() { video_max_bytes = parse_positive_limit(&value, "MCP_VIDEO_MAX_BYTES")?; }
	}
	if let Ok(value) = std::env::var("MCP_VIDEO_BATCH_MAX_BYTES") {
		if !value.trim().is_empty() { video_batch_max_bytes = parse_positive_limit(&value, "MCP_VIDEO_BATCH_MAX_BYTES")?; }
	}
	if let Ok(value) = std::env::var("MCP_PDF_MAX_BYTES") {
		if !value.trim().is_empty() { pdf_max_bytes = parse_positive_limit(&value, "MCP_PDF_MAX_BYTES")?; }
	}
	if let Ok(value) = std::env::var("MCP_PDF_BATCH_MAX_BYTES") {
		if !value.trim().is_empty() { pdf_batch_max_bytes = parse_positive_limit(&value, "MCP_PDF_BATCH_MAX_BYTES")?; }
	}
	if let Ok(env_limit) = std::env::var("MCP_IMAGE_BATCH_MAX_BYTES") {
		if !env_limit.trim().is_empty() {
			image_batch_max_bytes = parse_positive_limit(&env_limit, "MCP_IMAGE_BATCH_MAX_BYTES")?;
		}
	}
	if let Ok(env_value) = std::env::var("MCP_ENABLE_BINARY_READ_TOOLS") {
		if !env_value.trim().is_empty() {
			enable_binary_read_tools = parse_bool(&env_value, "MCP_ENABLE_BINARY_READ_TOOLS")?;
		}
	}
	if let Ok(env_roots) = std::env::var("MCP_ALLOWED_ROOTS") {
		for value in env_roots.split(',') {
			let trimmed = value.trim();
			if !trimmed.is_empty() {
				allowed_roots_raw.push(trimmed.to_string());
			}
		}
	}
	if let Ok(env_value) = std::env::var("MCP_REVIEW_ON_APPLY") {
		if !env_value.trim().is_empty() {
			review_on_apply = parse_bool(&env_value, "MCP_REVIEW_ON_APPLY")?;
		}
	}
	if let Ok(env_value) = std::env::var("MCP_EDIT_IGNORE_WHITESPACE") {
		if !env_value.trim().is_empty() {
			edit_ignore_whitespace = parse_bool(&env_value, "MCP_EDIT_IGNORE_WHITESPACE")?;
		}
	}
	if let Ok(env_enabled) = std::env::var("MCP_OTEL_ENABLED") {
		if !env_enabled.trim().is_empty() {
			otel_enabled = parse_bool(&env_enabled, "MCP_OTEL_ENABLED")?;
		}
	}
	if let Ok(env_endpoint) = std::env::var("MCP_OTEL_ENDPOINT") {
		if !env_endpoint.trim().is_empty() {
			otel_endpoint = env_endpoint;
		}
	}
	if let Ok(env_service) = std::env::var("MCP_OTEL_SERVICE_NAME") {
		if !env_service.trim().is_empty() {
			otel_service_name = env_service;
		}
	}
	if print_schema {
		let schema = config_schema();
		let payload = serde_json::to_string_pretty(&schema)?;
		println!("{}", payload);
		std::process::exit(0);
	}
	let cwd = std::env::current_dir()?;
	let workspace_roots = match std::env::var("POLYMR_FILE_ROOTS") {
		Ok(value) => parse_workspace_roots(&value).context("invalid POLYMR_FILE_ROOTS")?,
		Err(std::env::VarError::NotPresent) => Vec::new(),
		Err(err) => return Err(err).context("invalid POLYMR_FILE_ROOTS: expected UTF-8 JSON"),
	};
	let mut roots_input = Vec::new();
	if let Some(path) = root {
		roots_input.push(RootInput {
			path,
			default: Some(true),
			immutable: Vec::new(),
			deny: Vec::new(),
			allow: Vec::new(),
			blocked: None
		});
	}
	for value in allowed_roots_raw {
		if !value.trim().is_empty() {
			roots_input.push(
				RootInput {
					path: value,
					default: Some(false),
					immutable: Vec::new(),
					deny: Vec::new(),
					allow: Vec::new(),
					blocked: None
				}
			);
		}
	}
	let roots = build_root_configs(&roots_input, &cwd, false)?;
	let (roots, default_root, default_root_canon) = finalize_roots(roots, &cwd, &workspace_roots)?;
	let base = Config {
		roots,
		workspace_roots,
		default_root,
		default_root_canon,
		allow_escape,
		allow_local_http_urls: false,
		download_limits: download::Limits::default(),
		find_limit,
		include_hidden,
		search_max_bytes,
		search_summary_top,
		read_max_bytes,
		read_max_line_bytes,
		image_max_bytes,
		image_batch_max_bytes,
		pdf_max_bytes,
		pdf_batch_max_bytes,
		video_max_bytes,
		video_batch_max_bytes,
		audio_max_bytes,
		audio_batch_max_bytes,
		enable_binary_read_tools,
		review_on_apply,
		edit_ignore_whitespace,
		otel_enabled,
		otel_endpoint,
		otel_service_name,
		session_id: uuid::Uuid::new_v4().to_string()
	};
	if let Some(path) = config_path {
		let override_value = load_config_value(&path)?;
		return apply_config_override(base, &override_value, &cwd);
	}
	Ok(base)
}

pub fn init_tracing(config: &Config) {
	let _ = global::set_error_handler(|_| {});
	let resource = Resource::new(
		vec![
		opentelemetry::KeyValue::new(semconv::SERVICE_NAME, config.otel_service_name.clone()),
		opentelemetry::KeyValue::new(semconv::SERVICE_VERSION, env!("CARGO_PKG_VERSION")),
		opentelemetry::KeyValue::new("mcp.session_id", config.session_id.clone()),
		opentelemetry::KeyValue::new("mcp.root", config.default_root.display().to_string()),
		]
	);
	let tracing_layer = if config.otel_enabled {
		let exporter = opentelemetry_otlp::new_exporter().tonic().with_endpoint(config.otel_endpoint.clone());
		let provider = opentelemetry_otlp::new_pipeline()
			.tracing()
			.with_exporter(exporter)
			.with_trace_config(sdktrace::Config::default().with_resource(resource))
			.install_batch(opentelemetry_sdk::runtime::Tokio)
			.ok();
		if let Some(provider) = provider {
			let tracer = provider.tracer(config.otel_service_name.clone());
			global::set_tracer_provider(provider);
			Some(OpenTelemetryLayer::new(tracer))
		}
		else {
			None
		}
	}
	else {
		None
	};
	let fmt_layer = tracing_subscriber::fmt::layer().with_target(false).with_writer(std::io::stderr);
	// Transport diagnostics can carry request URLs or TLS material.
	let transport_filter = Targets::new().with_default(LevelFilter::TRACE)
		.with_targets(["reqwest", "hyper", "hyper_util", "hyper_rustls", "rustls", "tower_http"].map(|target| (target, LevelFilter::OFF)));
	let subscriber = tracing_subscriber::registry().with(transport_filter).with(fmt_layer);
	if let Some(layer) = tracing_layer {
		subscriber.with(layer).init();
	}
	else {
		subscriber.init();
	}
}

pub async fn run(config: Config) -> Result<()> {
	let stdin = io::stdin();
	let stdout = io::stdout();
	let mut reader = BufReader::new(stdin).lines();
	let mut writer = io::BufWriter::new(stdout);
	let mut config = config;
	while let Some(line) = reader.next_line().await? {
		if line.trim().is_empty() {
			continue;
		}
		let req: Request = match serde_json::from_str(&line) {
			Ok(req) => req,
			Err(err) => {
				let resp = Response::err(Value::Null, -32700, err.to_string());
				write_response(&mut writer, resp).await?;
				continue;
			}
		};
		if req.method == "initialize" {
			if let Err(err) = apply_initialize_config(&mut config, &req) {
				let resp = if let Some(protocol) = err.downcast_ref::<ProtocolError>() {
					Response::err(req.id.clone(), protocol.code, protocol.message.clone())
				}
				else {
					Response::err(req.id.clone(), -32000, err.to_string())
				};
				write_response(&mut writer, resp).await?;
				continue;
			}
		}
		let resp = handle_request(&config, req).await;
		write_response(&mut writer, resp).await?;
	}
	Ok(())
}

fn apply_initialize_config(config: &mut Config, req: &Request) -> Result<()> {
	let Some(value) = req.params
		.get("capabilities")
		.and_then(|caps| caps.get("experimental"))
		.and_then(|exp| exp.get("configuration")) else {
		return Ok(());
	};
	let cwd = std::env::current_dir()?;
	let updated = apply_config_override(config.clone(), value, &cwd)
		.map_err(|err| ProtocolError::new(-32602, err.to_string()))?;
	*config = updated;
	Ok(())
}

struct ToolOutcome {
	value: Value,
	meta: Option<Value>,
}

async fn handle_request(config: &Config, req: Request) -> Response {
	let method = req.method.clone();
	let tool_name = extract_tool_name(&method, &req.params);
	let request_root = extract_request_root(&method, &req.params);
	let preview_meta = if method == "tools/call" {
		parse_meta_preview(
			req.params
				.get("_meta")
				.and_then(|meta| meta.get("preview"))
		)
	}
	else {
		false
	};
	let span = info_span!(
		"mcp.request",
		"mcp.session_id" = %config.session_id,
		"mcp.method" = %method,
		"mcp.tool_name" = tool_name.as_deref().unwrap_or(""),
		"mcp.root" = %config.default_root.display(),
		"mcp.request_root" = request_root.as_deref().unwrap_or(""),
		"mcp.is_error" = tracing::field::Empty,
		"mcp.error_code" = tracing::field::Empty,
		"mcp.mode" = tracing::field::Empty,
		"mcp.count" = tracing::field::Empty,
		"mcp.response_bytes" = tracing::field::Empty,
	);
	let _guard = span.enter();
	match route(config, &req).await {
		Ok(outcome) => {
			record_result(&span, &outcome.value);
			let merged_meta = merge_meta(preview_meta, outcome.meta);
			if let Some(meta) = merged_meta {
				Response::ok_with_meta(req.id, outcome.value, meta)
			}
			else {
				Response::ok(req.id, outcome.value)
			}
		}
		Err(err) => {
			if let Some(protocol) = err.downcast_ref::<ProtocolError>() {
				Response::err(req.id, protocol.code, protocol.message.clone())
			}
			else {
				Response::err(req.id, -32000, err.to_string())
			}
		}
	}
}

async fn route(config: &Config, req: &Request) -> Result<ToolOutcome> {
	match req.method.as_str() {
		"initialize" => Ok(
			ToolOutcome {
				value: json!({
					"serverInfo": {
                "name": "mcp-fs",
                "version": "0.1.0"
            },
					"configSchema": config_schema(),
					"capabilities": {
                "resources": {
                    "read": true,
                    "list": true
                },
                "tools": {
                    "list": true,
                    "call": true
                },
                "experimental": {
                    "policy": { "enabled": true }
                },
                "_meta": {
                    "server": "mcp-fs",
                    "vendor": "celerex"
                }
            }
				}),
				meta: None
			}
		),
		"tools/list" => Ok(ToolOutcome {
			value: json!({
				"tools": tool_definitions(config),
			}),
			meta: None
		}),
		"tools/call" => {
			let name = req.params
				.get("name")
				.and_then(Value::as_str)
				.ok_or_else(|| ProtocolError::new(-32602, "name is required"))?;
			let arguments = req.params
				.get("arguments")
				.cloned()
				.unwrap_or_else(|| json!({}));
			let meta = req.params
				.get("_meta")
				.cloned()
				.unwrap_or_else(|| json!({}));
			execute_tool(
				config,
				name,
				&arguments,
				&meta
			).await
		}
		"resources/list" => Ok(ToolOutcome {
			value: resources_list(),
			meta: None
		}),
		"resources/read" => Ok(ToolOutcome {
			value: resources_read(req)?,
			meta: None
		}),
		_ => Err(ProtocolError::new(-32601, "method not found").into()),
	}
}

async fn run_tool<F, Fut>(
	name: &str,
	config: &CallConfig,
	preview: Option<bool>,
	handler: F) -> ToolOutcome
where
	F: FnOnce() -> Fut,
	Fut: std::future::Future<Output = Result<Value>>, {
	match handler().await {
		Ok(structured) => {
			let (value, meta) = tool_success(
				name,
				structured,
				config,
				preview
			);
			ToolOutcome {
				value,
				meta
			}
		},
		Err(err) => {
			let meta = err.downcast_ref::<RequestedScopeError>().map(|error| json!({
				"requested_scopes": error.scopes
			}));
			ToolOutcome {
				value: tool_error(name, &err),
				meta
			}
		}
	}
}

fn resources_list() -> Value {
	json!({
		"resources": [
			{
				"uri": REVIEW_RESOURCE_URI,
				"name": "Review UI",
				"mimeType": "text/html;profile=mcp-app"
			}
		]
	})
}

fn resources_read(req: &Request) -> Result<Value> {
	let uri = req.params
		.get("uri")
		.and_then(Value::as_str)
		.ok_or_else(|| ProtocolError::new(-32602, "uri is required"))?;
	if uri == REVIEW_RESOURCE_URI {
		return Ok(
			json!({
				"contents": [
				{
					"uri": uri,
					"mimeType": "text/html;profile=mcp-app",
					"text": review_index_html()
				}
			]
			})
		);
	}
	Err(ProtocolError::new(-32000, "resource not found").into())
}

#[cfg(windows)]
fn media_file_uri(path: &Path) -> Option<String> {
	url::Url::from_file_path(path).map(Into::into)
		.map_err(|_| warn!("could not convert media path to a file URI")).ok()
}

#[cfg(not(windows))]
fn media_file_uri(path: &Path) -> Option<String> {
	let mut uri = String::from("file://");
	for byte in path.as_os_str().as_encoded_bytes() {
		if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
			uri.push(*byte as char);
		}
		else {
			uri.push_str(&format!("%{:02X}", byte));
		}
	}
	Some(uri)
}

fn tool_success(
	name: &str,
	structured: Value,
	config: &CallConfig,
	preview: Option<bool>) -> (Value, Option<Value>) {
	let message = tool_message(
		name,
		&structured,
		config,
		preview
	);
	let structured_content = structured;
	let serialized = if name == "edit_file" {
		let path = structured_content.get("path")
			.and_then(Value::as_str)
			.unwrap_or("file");
		let match_count = get_u64(&structured_content, "match_count").unwrap_or(0);
		format!("Successfully updated {} matches in {}", match_count, path)
	}
	else if name == "write_file" {
		let path = structured_content.get("path")
			.and_then(Value::as_str)
			.unwrap_or("file");
		let bytes_written = get_u64(&structured_content, "bytes_written").unwrap_or(0);
		format!("Wrote {} bytes to {}", bytes_written, path)
	}
	else {
		serde_json::to_string_pretty(&structured_content).unwrap_or_else(|_| structured_content.to_string())
	};
	let content = if name == "read_file" || name == "read_multiple_files" {
		let entries: Vec<&Value> = if name == "read_file" { vec![&structured_content] }
		else { structured_content.get("files").and_then(Value::as_array).map(|files| files.iter().collect()).unwrap_or_default() };
		if entries.iter().any(|entry| matches!(entry.get("type").and_then(Value::as_str), Some("image" | "audio" | "video" | "pdf"))) {
			let mut blocks = Vec::new();
			for entry in entries {
				if entry.get("type").and_then(Value::as_str) == Some("image") {
					blocks.push(json!({ "type": "text", "text": format!("Image: {} ({}; {} bytes)", entry.get("path").and_then(Value::as_str).unwrap_or("file"), entry.get("mimeType").and_then(Value::as_str).unwrap_or("image"), entry.get("bytes_read").and_then(Value::as_u64).unwrap_or(0)) }));
					blocks.push(json!({ "type": "image", "data": entry.get("content"), "mimeType": entry.get("mimeType") }));
				}
				else if let Some(kind @ ("audio" | "video" | "pdf")) = entry.get("type").and_then(Value::as_str) {
					blocks.push(json!({ "type": "text", "text": format!("{}: {} ({}; {} bytes)", kind, entry.get("path").and_then(Value::as_str).unwrap_or("file"), entry.get("mimeType").and_then(Value::as_str).unwrap_or("binary"), entry.get("bytes_read").and_then(Value::as_u64).unwrap_or(0)) }));
					if kind == "audio" {
						blocks.push(json!({ "type": "audio", "data": entry.get("content"), "mimeType": entry.get("mimeType") }));
					}
					else {
						blocks.push(json!({ "type": "resource", "resource": { "uri": entry.get("uri"), "mimeType": entry.get("mimeType"), "blob": entry.get("content") } }));
					}
				}
				else { blocks.push(json!({ "type": "text", "text": serde_json::to_string_pretty(entry).unwrap_or_else(|_| entry.to_string()) })); }
			}
			blocks
		}
		else { vec![json!({ "type": "text", "text": serialized })] }
	}
	else { vec![json!({ "type": "text", "text": serialized })] };
	let meta = {
		let mut meta = serde_json::Map::new();
		meta.insert("displayMessage".to_string(), Value::String(message));
		let should_include_review_ui = match name {
			"edit_file" => preview.unwrap_or(false) || config.review_on_apply,
			"write_file" => preview.unwrap_or(false) || config.review_on_apply,
			_ => false,
		};
		if should_include_review_ui {
			meta.insert("ui".to_string(), json!({
				"resourceUri": REVIEW_RESOURCE_URI
			}));
		}
		Some(Value::Object(meta))
	};
	(
		json!({
			"structuredContent": structured_content,
			"content": content
		}),
		meta
	)
}

fn tool_error(_name: &str, err: &anyhow::Error) -> Value {
	let message = err.to_string();
	let code = error_code(&message);
	json!({
		"isError": true,
		"structuredContent": {
			"code": code,
			"message": message
		},
		"content": [
			{
				"type": "text",
				"text": json!({
					"code": code,
					"message": message
				}).to_string()
			}
		],
		"_meta": {
			"displayMessage": message
		}
	})
}

struct WhitespaceMatch {
	start: usize,
	end: usize,
}

fn whitespace_tolerant_matches(content: &str, find: &str) -> Result<Vec<WhitespaceMatch>> {
	let trimmed = find.trim_matches(|c| c == ' ' || c == '\t');
	if trimmed.is_empty() {
		return Ok(Vec::new());
	}
	let regex = build_whitespace_tolerant_regex(find)?;
	let mut matches = Vec::new();
	for matched in regex.find_iter(content) {
		let start = matched.start();
		let mut end = matched.end();
		if end < content.len() {
			if let Some(next) = content[end..].chars().next() {
				if next != '\n' {
					while end > start {
						let byte = content.as_bytes()[end - 1];
						if byte == b' ' || byte == b'\t' {
							end -= 1;
						}
						else {
							break;
						}
					}
				}
			}
		}
		matches.push(
			WhitespaceMatch {
				start,
				end,
			}
		);
	}
	Ok(matches)
}

fn build_whitespace_tolerant_regex(find: &str) -> Result<Regex> {
	let mut inner = String::new();
	let mut in_ws = false;
	for ch in find.chars() {
		match ch {
			' ' | '\t' => {
				if !in_ws {
					inner.push_str(r"[ \t]*");
					in_ws = true;
				}
			}
			'\n' => {
				inner.push_str(r"[ \t]*\r?\n[ \t]*");
				in_ws = true;
			}
			_ => {
				inner.push_str(&regex::escape(&ch.to_string()));
				in_ws = false;
			}
		}
	}
	let pattern = format!(r"[ \t]*{}[ \t]*", inner);
	Regex::new(&pattern).map_err(|err| anyhow!("invalid whitespace-tolerant pattern: {}", err))
}

fn build_whitespace_replacement(matched: &str, find: &str, replace: &str) -> String {
	let line_ending = if matched.contains("\r\n") {
		"\r\n"
	}
	else {
		"\n"
	};
	let find_lines = split_edit_lines(find);
	let replace_lines = split_edit_lines(replace);
	let matched_lines = split_edit_lines(matched);
	let multiline = find_lines.len() > 1;
	let base_leading = matched_lines
		.first()
		.map(|line| leading_whitespace(line))
		.unwrap_or("");
	let find_leading_first = find_lines
		.first()
		.map(|line| leading_whitespace(line))
		.unwrap_or("");
	let find_first_has_leading = !find_leading_first.is_empty();
	let mut output_lines = Vec::with_capacity(replace_lines.len());
	for (index, replace_line) in replace_lines.iter().enumerate() {
		let matched_line = matched_lines.get(index).copied().unwrap_or("");
		let matched_leading = if matched_line.is_empty() {
			base_leading
		}
		else {
			leading_whitespace(matched_line)
		};
		let find_leading = find_lines
			.get(index)
			.map(|line| leading_whitespace(line))
			.unwrap_or("");
		let replace_leading = leading_whitespace(replace_line);
		let replace_without_leading = &replace_line[replace_leading.len()..];
		let leading = if replace_leading == find_leading {
			matched_leading
		}
		else if !multiline {
			if find_first_has_leading {
				replace_leading
			}
			else {
				matched_leading
			}
		}
		else if index == 0 {
			if find_first_has_leading {
				replace_leading
			}
			else {
				matched_leading
			}
		}
		else {
			replace_leading
		};
		output_lines.push(format!("{}{}", leading, replace_without_leading));
	}
	output_lines.join(line_ending)
}

fn split_edit_lines(text: &str) -> Vec<&str> {
	text.split('\n')
		.map(|line| line.strip_suffix('\r').unwrap_or(line))
		.collect()
}

fn leading_whitespace(text: &str) -> &str {
	let index = text
		.char_indices()
		.find(|(_, ch)| *ch != ' ' && *ch != '\t')
		.map(|(idx, _)| idx)
		.unwrap_or(text.len());
	&text[..index]
}

async fn edit_file_tool(
	config: &CallConfig,
	args: &Value,
	preview: bool,
	default_root: &PathBuf) -> Result<Value> {
	let path = args.get("path")
		.and_then(Value::as_str)
		.ok_or_else(|| anyhow!("path is required"))?;
	let edits = args.get("edits").ok_or_else(|| anyhow!("edits is required"))?.as_array()
		.ok_or_else(|| anyhow!("edits must be an array"))?;
	if edits.is_empty() {
		return Err(anyhow!("edits is empty"));
	}
	let edits = edits.iter()
		.enumerate()
		.map(
			|(index, edit)| {
				let find = edit.get("find")
					.and_then(Value::as_str)
					.ok_or_else(|| anyhow!("find is required"))?;
				let replace = edit.get("replace")
					.and_then(Value::as_str)
					.ok_or_else(|| anyhow!("replace is required"))?;
				if find.is_empty() {
					return Err(anyhow!("find text is empty at index {}, no changes applied", index));
				}
				Ok((find.to_string(), replace.to_string()))
			})
		.collect::<Result<Vec<_>>>()?;
	let resolved = resolve_path_for_call(config, path)
		.map_err(
			|err| {
				if err.downcast_ref::<DeniedScopeError>().is_some() {
					return err;
				}
				if err.to_string().contains("path outside root") && !config.allow_escape && !config.policy_active {
					let scope = requested_scope_for_path("write", path, default_root);
					return RequestedScopeError {
						scopes: vec![scope]
					}.into();
				}
				anyhow!("invalid path {}: {}", path, err)
			}
		)?;
	ensure_writable_root(config, &resolved)?;
	let rel_path = match resolved.root_index {
		Some(index) => relative_to_root(&config.roots[index].path, &resolved.absolute),
		None => resolved.absolute
			.to_string_lossy()
			.to_string(),
	};
	let existing = tokio::fs::read_to_string(&resolved.absolute).await.map_err(|err| format_io_error("read", &rel_path, err.into()))?;
	let mut updated = existing.clone();
	let mut total_matches = 0usize;
	for (index, (find, replace)) in edits.iter().enumerate() {
		if config.edit_ignore_whitespace {
			let matches = whitespace_tolerant_matches(&updated, find)?;
			if matches.is_empty() {
				return Err(anyhow!("find text not found at index {}, no changes applied", index));
			}
			if matches.len() > 1 {
				return Err(anyhow!("find text not unique at index {}, no changes applied", index));
			}
			let matched = &matches[0];
			let matched_text = &updated[matched.start..matched.end];
			let replacement = build_whitespace_replacement(matched_text, find, replace);
			updated = format!("{}{}{}", &updated[..matched.start], replacement, &updated[matched.end..]);
			total_matches += 1;
			continue;
		}
		let match_count = updated.match_indices(find).count();
		if match_count == 0 {
			return Err(anyhow!("find text not found at index {}, no changes applied", index));
		}
		if match_count > 1 {
			return Err(anyhow!("find text not unique at index {}, no changes applied", index));
		}
		updated = updated.replacen(find, replace, 1);
		total_matches += match_count;
	}
	let structured = json!({
		"path": rel_path,
		"match_count": total_matches,
		"original": existing,
		"new": updated,
		"diff": make_diff(&existing, &updated, &rel_path)
	});
	let should_review = preview || config.review_on_apply;
	if should_review {}
	if !preview {
		tokio::fs::write(&resolved.absolute, updated).await.map_err(|err| format_io_error("write", &rel_path, err.into()))?;
	}
	Ok(structured)
}

fn tool_message(
	name: &str,
	structured: &Value,
	config: &CallConfig,
	preview: Option<bool>) -> String {
	match name {
		"list_roots" => {
			let count = structured.get("roots")
				.and_then(Value::as_array)
				.map(|items| items.len())
				.unwrap_or(0);
			format!("Listed {} root(s).", count)
		}
		"find_files" => {
			let count = get_u64(structured, "count").unwrap_or(0);
			let truncated = structured.get("truncated")
				.and_then(Value::as_bool)
				.unwrap_or(false);
			let limit = structured.get("limit")
				.and_then(Value::as_u64)
				.map(|value| value.to_string());
			if truncated {
				if let Some(limit) = limit {
					format!("Found {} file(s). Results truncated at limit {}.", count, limit)
				}
				else {
					format!("Found {} file(s). Results truncated.", count)
				}
			}
			else {
				format!("Found {} file(s).", count)
			}
		}
		"search_files" => {
			let count = get_u64(structured, "count").unwrap_or(0);
			let total_files = get_u64(structured, "total_files").unwrap_or(count);
			let mode = structured.get("mode")
				.and_then(Value::as_str)
				.unwrap_or("full");
			match mode {
				"full" => format!("Returned matches for {} file(s).", count),
				"reduced" => {
					let max_bytes = config.search_max_bytes.unwrap_or(0);
					format!(
						"Result exceeded {} bytes; context lines were removed. Returned matches for {} file(s).",
						max_bytes, count
					)
				}
				"summary" => {
					let max_bytes = config.search_max_bytes.unwrap_or(0);
					if count < total_files {
						format!(
							"Result exceeded {} bytes even without context. Returning counts for {} of {} files.",
							max_bytes, count, total_files
						)
					}
					else {
						format!(
							"Result exceeded {} bytes even without context. Returning counts for {} file(s).",
							max_bytes, count
						)
					}
				}
				_ => format!("Returned matches for {} file(s).", count),
			}
		}
		"read_file" => {
			let count = get_u64(structured, "count").unwrap_or(0);
			let total = get_u64(structured, "total").unwrap_or(count);
			let start_line = get_u64(structured, "start_line").unwrap_or(1);
			let path = structured.get("path")
				.and_then(Value::as_str)
				.unwrap_or("file");
			if structured.get("code")
				.and_then(Value::as_str)
				.map(|code| code == "EMPTY_RANGE")
				.unwrap_or(false) {
				return format!(
					"No lines returned from {}: start_line {} exceeds total {}.",
					path, start_line, total
				);
			}
			format!(
				"Read {} line(s) from {} (start line {}, total {}).",
				count, path, start_line, total
			)
		}
		"read_multiple_files" => {
			let count = structured.get("files")
				.and_then(Value::as_array)
				.map(|files| files.len())
				.unwrap_or(0);
			format!("Read {} file(s).", count)
		}
		"move_file" => {
			let from = structured.get("from")
				.and_then(Value::as_str)
				.unwrap_or("source");
			let to = structured.get("to")
				.and_then(Value::as_str)
				.unwrap_or("destination");
			format!("Moved {} to {}", from, to)
		}
		"delete_file" => {
			let deleted_count = structured.get("deleted_count")
				.and_then(Value::as_u64)
				.unwrap_or(0);
			let failed_count = structured.get("failed_count")
				.and_then(Value::as_u64)
				.unwrap_or(0);
			if failed_count == 0 {
				format!("Deleted {} path(s)", deleted_count)
			}
			else {
				format!("Delete finished: {} succeeded, {} failed", deleted_count, failed_count)
			}
		}
		"download_file" => format!("Downloaded {} bytes.", get_u64(structured, "bytes_written").unwrap_or(0)),
		"write_file" => {
			let path = structured.get("path")
				.and_then(Value::as_str)
				.unwrap_or("file");
			if preview.unwrap_or(false) {
				format!("Preview generated for {}. No changes were applied.", path)
			}
			else {
				format!("Write to {}", path)
			}
		}
		"edit_file" => {
			let path = structured.get("path")
				.and_then(Value::as_str)
				.unwrap_or("file");
			format!("Edit {}", path)
		}
		_ => "Completed tool call.".to_string(),
	}
}

fn get_u64(value: &Value, key: &str) -> Option<u64> {
	value.get(key).and_then(Value::as_u64)
}

#[allow(dead_code)]
fn format_bytes(bytes: u64) -> String {
	const KB: f64 = 1024.0;
	const MB: f64 = 1024.0 * 1024.0;
	const GB: f64 = 1024.0 * 1024.0 * 1024.0;
	let bytes_f = bytes as f64;
	if bytes_f < KB {
		return format!("{} B", bytes);
	}
	if bytes_f < MB {
		return format_compact(bytes_f / KB, "KB");
	}
	if bytes_f < GB {
		return format_compact(bytes_f / MB, "MB");
	}
	format_compact(bytes_f / GB, "GB")
}

#[allow(dead_code)]
fn format_compact(value: f64, unit: &str) -> String {
	let rounded = (value * 10.0).round() / 10.0;
	let fractional = (rounded - rounded.floor()).abs();
	if fractional < 0.05 {
		format!("{:.0} {}", rounded, unit)
	}
	else {
		format!("{:.1} {}", rounded, unit)
	}
}

fn parse_meta_preview(value: Option<&Value>) -> bool {
	match value {
		Some(Value::Bool(flag)) => *flag,
		Some(Value::String(text)) => text.eq_ignore_ascii_case("true"),
		_ => false,
	}
}

fn merge_meta(preview: bool, extra: Option<Value>) -> Option<Value> {
	let mut obj = serde_json::Map::new();
	if preview {
		obj.insert("preview".to_string(), Value::Bool(true));
	}
	if let Some(Value::Object(map)) = extra {
		for (key, value) in map {
			obj.insert(key, value);
		}
	}
	if obj.is_empty() {
		None
	}
	else {
		Some(Value::Object(obj))
	}
}

fn config_schema() -> Value {
	json!({
		"$schema": "http://json-schema.org/draft-07/schema#",
		"title": "mcp-fs configuration",
		"type": "object",
		"additionalProperties": false,
		"properties": {
			"roots": {
				"type": "array",
				"description": "Allowed roots. Relative paths use the default root, or the server working directory if none is marked default.",
				"items": {
					"type": "object",
					"additionalProperties": false,
					"properties": {
						"path": { "type": "string", "description": "Absolute or root-relative path." },
						"default": { "type": "boolean", "description": "True when this is the default root." },
						"immutable": {
							"type": "array",
							"items": { "type": "string" },
							"description": "Glob patterns that disallow write/edit/move/delete. If empty or missing, everything is mutable."
						},
						"deny": {
							"type": "array",
							"items": { "type": "string" },
							"description": "Glob patterns to exclude from all operations."
						},
						"allow": {
							"type": "array",
							"items": { "type": "string" },
							"description": "Glob patterns to include; anything not matching is denied."
						},
						"blocked": {
							"type": "boolean",
							"description": "Block this root when used in _meta.policy.",
							"scope": "policy"
						}
					},
					"required": ["path"]
				}
			},
			"allow_local_http_urls": {
				"type": "boolean",
				"title": "Allow local HTTP(S) URLs",
				"default": false,
				"description": "Allow download_file to reach local and internal HTTP(S) URLs. A per-call policy value overrides this setting.",
				"scope": "any",
				"audience": "human"
			},
			"download_max_bytes": {
				"type": "integer", "minimum": 1, "maximum": u64::MAX, "default": download::DEFAULT_MAX_BYTES,
				"description": "Maximum raw response body bytes per download.", "scope": "any", "audience": "human"
			},
			"download_timeout_seconds": {
				"type": "integer", "minimum": 1, "maximum": download::MAX_TIMEOUT_SECONDS, "default": download::DEFAULT_TIMEOUT_SECONDS,
				"description": "Total download deadline in seconds, including redirects and body streaming.", "scope": "any", "audience": "human"
			},
			"download_max_redirects": {
				"type": "integer", "minimum": 0, "maximum": u64::MAX, "default": download::DEFAULT_MAX_REDIRECTS,
				"description": "Maximum redirects followed per download. Zero disallows all redirects.", "scope": "any", "audience": "human"
			},
			"allow_escape": {
				"type": "boolean",
				"description": "Allow paths outside configured roots.",
				"scope": "configuration"
			},
		"find_limit": {
			"type": "integer",
			"minimum": 0,
			"description": "Default limit for find_files.",
			"audience": "human"
		},
			"include_hidden": {
				"type": "boolean",
				"description": "Include hidden files in find_files/search_files.",
				"scope": "any",
				"audience": "human"
			},
		"search_max_bytes": {
			"type": "integer",
			"minimum": 0,
			"description": "Max output bytes for search_files.",
			"audience": "human"
			},
			"search_summary_top": {
				"type": "integer",
				"minimum": 0,
				"description": "Top N files for summary.",
				"audience": "human"
			},
			"read_max_bytes": {
				"type": "integer",
				"minimum": 0,
				"description": "Max output bytes for read_file.",
				"audience": "human"
			},
			"read_max_line_bytes": {
				"type": "integer",
				"minimum": 0,
				"description": "Max bytes per line.",
				"audience": "human"
			},
			"image_max_bytes": {
				"type": "integer", "minimum": 1, "default": 4194304,
				"description": "Maximum bytes per image for read_file and read_multiple_files; zero and null are invalid.",
				"scope": "configuration", "audience": "human"
			},
			"audio_max_bytes": { "type": "integer", "minimum": 1, "default": 8388608, "description": "Maximum raw bytes per audio; zero and null invalid.", "scope": "configuration", "audience": "human" },
			"audio_batch_max_bytes": { "type": "integer", "minimum": 1, "default": 25165824, "description": "Maximum aggregate raw audio bytes per batch; zero and null invalid.", "scope": "configuration", "audience": "human" },
			"video_max_bytes": { "type": "integer", "minimum": 1, "default": 16777216, "description": "Maximum raw bytes per video; zero and null invalid.", "scope": "configuration", "audience": "human" },
			"video_batch_max_bytes": { "type": "integer", "minimum": 1, "default": 33554432, "description": "Maximum aggregate raw video bytes per batch; zero and null invalid.", "scope": "configuration", "audience": "human" },
			"pdf_max_bytes": { "type": "integer", "minimum": 1, "default": 8388608, "description": "Maximum raw bytes per pdf; zero and null invalid.", "scope": "configuration", "audience": "human" },
			"pdf_batch_max_bytes": { "type": "integer", "minimum": 1, "default": 25165824, "description": "Maximum aggregate raw pdf bytes per batch; zero and null invalid.", "scope": "configuration", "audience": "human" },
			"image_batch_max_bytes": {
				"type": "integer", "minimum": 1, "default": 12582912,
				"description": "Maximum aggregate raw image bytes per read_multiple_files call; zero and null are invalid.",
				"scope": "configuration", "audience": "human"
			},
			"enable_binary_read_tools": {
				"type": "boolean",
				"description": "Expose binary read tools (read_file_binary/read_multiple_files_binary) in tools/list.",
				"scope": "configuration",
				"audience": "human"
			},
			"review_on_apply": {
				"type": "boolean",
				"description": "Generate review artifacts for non-preview edit/write calls.",
				"scope": "any"
			},
			"edit_ignore_whitespace": {
				"type": "boolean",
				"description": "Allow edit_file to ignore spaces and tabs when matching.",
				"scope": "configuration"
			},
			"otel_enabled": {
				"type": "boolean",
				"description": "Enable tracing.",
				"scope": "configuration"
			},
			"otel_endpoint": {
				"type": "string",
				"description": "OTLP endpoint.",
				"scope": "configuration"
			},
			"otel_service_name": {
				"type": "string",
				"description": "OTEL service.name.",
				"scope": "configuration"
			}
		}
	})
}

fn load_config_value(path: &str) -> Result<Value> {
	let content = std::fs::read_to_string(path).map_err(|err| anyhow!("failed to read config {}: {}", path, err))?;
	let value: Value = serde_json::from_str(&content).map_err(|err| anyhow!("failed to parse config {}: {}", path, err))?;
	Ok(value)
}

fn apply_config_override(base: Config, value: &Value, cwd: &PathBuf) -> Result<Config> {
	let obj = value.as_object().ok_or_else(|| anyhow!("config must be an object"))?;
	let mut next = base.clone();
	for (key, value) in obj {
		match key.as_str() {
			"roots" => {
				let inputs = parse_root_inputs(value, false)?;
				let roots = build_root_configs(&inputs, cwd, false)?;
				let (roots, default_root, default_root_canon) = finalize_roots(roots, cwd, &next.workspace_roots)?;
				next.roots = roots;
				next.default_root = default_root;
				next.default_root_canon = default_root_canon;
			}
			"allow_local_http_urls" => {
				next.allow_local_http_urls = value.as_bool().ok_or_else(|| anyhow!("allow_local_http_urls must be a boolean"))?;
			}
			"download_max_bytes" | "download_timeout_seconds" | "download_max_redirects" => {
				apply_download_limit(&mut next.download_limits, key, value)?;
			}
			"allow_escape" => {
				if !value.is_null() {
					next.allow_escape = value.as_bool().ok_or_else(|| anyhow!("allow_escape must be a boolean"))?;
				}
			}
		"find_limit" => {
			next.find_limit = parse_optional_usize_value(value, "find_limit")?;
		}
		"include_hidden" => {
			if !value.is_null() {
				next.include_hidden = value.as_bool().ok_or_else(|| anyhow!("include_hidden must be a boolean"))?;
			}
		}
		"search_max_bytes" => {
			next.search_max_bytes = parse_optional_usize_value(value, "search_max_bytes")?;
		}
			"search_summary_top" => {
				next.search_summary_top = parse_optional_usize_value(value, "search_summary_top")?;
			}
			"read_max_bytes" => {
				next.read_max_bytes = parse_optional_usize_value(value, "read_max_bytes")?;
			}
			"read_max_line_bytes" => {
				next.read_max_line_bytes = parse_optional_usize_value(value, "read_max_line_bytes")?;
			}
			"image_max_bytes" => {
				next.image_max_bytes = parse_positive_limit_value(value, "image_max_bytes")?;
			}
			"audio_max_bytes" => { next.audio_max_bytes = parse_positive_limit_value(value, "audio_max_bytes")?; }
			"audio_batch_max_bytes" => { next.audio_batch_max_bytes = parse_positive_limit_value(value, "audio_batch_max_bytes")?; }
			"video_max_bytes" => { next.video_max_bytes = parse_positive_limit_value(value, "video_max_bytes")?; }
			"video_batch_max_bytes" => { next.video_batch_max_bytes = parse_positive_limit_value(value, "video_batch_max_bytes")?; }
			"pdf_max_bytes" => { next.pdf_max_bytes = parse_positive_limit_value(value, "pdf_max_bytes")?; }
			"pdf_batch_max_bytes" => { next.pdf_batch_max_bytes = parse_positive_limit_value(value, "pdf_batch_max_bytes")?; }
			"image_batch_max_bytes" => {
				next.image_batch_max_bytes = parse_positive_limit_value(value, "image_batch_max_bytes")?;
			}
			"enable_binary_read_tools" => {
				if !value.is_null() {
					next.enable_binary_read_tools = value.as_bool().ok_or_else(|| anyhow!("enable_binary_read_tools must be a boolean"))?;
				}
			}
			"review_on_apply" => {
				if !value.is_null() {
					next.review_on_apply = value.as_bool().ok_or_else(|| anyhow!("review_on_apply must be a boolean"))?;
				}
			}
			"edit_ignore_whitespace" => {
				if !value.is_null() {
					next.edit_ignore_whitespace = value.as_bool().ok_or_else(|| anyhow!("edit_ignore_whitespace must be a boolean"))?;
				}
			}
			"otel_enabled" => {
				if !value.is_null() {
					next.otel_enabled = value.as_bool().ok_or_else(|| anyhow!("otel_enabled must be a boolean"))?;
				}
			}
			"otel_endpoint" => {
				if !value.is_null() {
					next.otel_endpoint = value.as_str().ok_or_else(|| anyhow!("otel_endpoint must be a string"))?.to_string();
				}
			}
			"otel_service_name" => {
				if !value.is_null() {
					next.otel_service_name = value.as_str().ok_or_else(|| anyhow!("otel_service_name must be a string"))?.to_string();
				}
			}
			_ => return Err(anyhow!("unknown config key: {}", key)),
		}
	}
	Ok(next)
}

fn apply_download_limit(limits: &mut download::Limits, key: &str, value: &Value) -> Result<()> {
	let (limit, min, max) = match key {
		"download_max_bytes" => (&mut limits.max_bytes, 1, u64::MAX),
		"download_timeout_seconds" => (&mut limits.timeout_seconds, 1, download::MAX_TIMEOUT_SECONDS),
		"download_max_redirects" => (&mut limits.max_redirects, 0, u64::MAX),
		_ => return Err(anyhow!("unknown download limit: {key}")),
	};
	*limit = value.as_u64().filter(|number| (min..=max).contains(number))
		.ok_or_else(|| anyhow!("{key} must be an integer between {min} and {max}"))?;
	Ok(())
}

fn parse_optional_usize_value(value: &Value, label: &str) -> Result<Option<usize>> {
	if value.is_null() {
		return Ok(None);
	}
	let number = value.as_u64().ok_or_else(|| anyhow!("{} must be a non-negative integer", label))?;
	if number == 0 {
		return Ok(None);
	}
	Ok(Some(number as usize))
}

fn parse_positive_limit_value(value: &Value, label: &str) -> Result<usize> {
	let number = value.as_u64().ok_or_else(|| anyhow!("{} must be a positive integer (bytes)", label))?;
	usize::try_from(number).ok().filter(|limit| *limit > 0)
		.ok_or_else(|| anyhow!("{} must be a positive integer (bytes) within platform limits", label))
}

fn parse_root_inputs(value: &Value, allow_blocked: bool) -> Result<Vec<RootInput>> {
	let items = value.as_array().ok_or_else(|| anyhow!("roots must be an array"))?;
	let mut roots = Vec::new();
	for item in items {
		let obj = item.as_object().ok_or_else(|| anyhow!("root entries must be objects"))?;
		let mut path: Option<String> = None;
		let mut default: Option<bool> = None;
		let mut immutable: Vec<String> = Vec::new();
		let mut deny: Vec<String> = Vec::new();
		let mut allow: Vec<String> = Vec::new();
		let mut blocked: Option<bool> = None;
		for (key, value) in obj {
			match key.as_str() {
				"path" => {
					path = Some(value.as_str().ok_or_else(|| anyhow!("root.path must be a string"))?.to_string());
				}
				"default" => {
					default = Some(value.as_bool().ok_or_else(|| anyhow!("root.default must be a boolean"))?);
				}
				"immutable" => {
					immutable = parse_string_list(value, "root.immutable")?;
				}
				"deny" => {
					deny = parse_string_list(value, "root.deny")?;
				}
				"allow" => {
					allow = parse_string_list(value, "root.allow")?;
				}
				"blocked" => {
					if allow_blocked {
						blocked = Some(value.as_bool().ok_or_else(|| anyhow!("root.blocked must be a boolean"))?);
					}
				}
				_ => return Err(anyhow!("unknown root field: {}", key)),
			}
		}
		let path = path.ok_or_else(|| anyhow!("root.path is required"))?;
		roots.push(RootInput {
			path,
			default,
			immutable,
			deny,
			allow,
			blocked
		});
	}
	Ok(roots)
}

fn parse_string_list(value: &Value, label: &str) -> Result<Vec<String>> {
	let list = value.as_array().ok_or_else(|| anyhow!("{} must be an array", label))?;
	Ok(
		list.iter()
			.filter_map(|item| item.as_str().map(|value| value.to_string()))
			.collect()
	)
}

fn parse_workspace_roots(value: &str) -> Result<Vec<RootConfig>> {
	#[derive(Deserialize)]
	#[serde(untagged, deny_unknown_fields)]
	enum WorkspaceRoot {
		Entry { path: String, primary: bool },
	}

	let entries: Vec<WorkspaceRoot> = serde_json::from_str(value)
		.context("expected a JSON array of {path, primary} objects")?;
	anyhow::ensure!(
		entries.iter().filter(|entry| matches!(entry, WorkspaceRoot::Entry { primary: true, .. })).count() == 1,
		"expected exactly one primary root"
	);
	entries.into_iter().enumerate().map(|(index, WorkspaceRoot::Entry { path, .. })| {
		let path = PathBuf::from(path);
		anyhow::ensure!(path.is_absolute(), "entry {index}: path must be absolute");
		let path_canon = path.canonicalize().with_context(|| format!("entry {index}: cannot resolve directory {}", path.display()))?;
		anyhow::ensure!(path_canon.is_dir(), "entry {index}: path must be a directory");
		let path = if path.components().any(|part| part == Component::ParentDir) {
			path_canon.clone()
		}
		else {
			fs::normalize_path(&path)
		};
		Ok(RootConfig {
			display: path.to_string_lossy().into_owned(),
			path,
			path_canon,
			default: false,
			immutable: Vec::new(),
			deny: Vec::new(),
			allow: Vec::new(),
			workspace_parent: None,
		})
	}).collect()
}

fn build_root_configs(inputs: &[RootInput], cwd: &PathBuf, allow_blocked: bool) -> Result<Vec<RootConfig>> {
	let mut roots = Vec::new();
	for input in inputs {
		if input.blocked.is_some() && !allow_blocked {
			return Err(anyhow!("root.blocked is only allowed in policy"));
		}
		let mut path = PathBuf::from(&input.path);
		if !path.is_absolute() {
			path = cwd.join(path);
		}
		let normalized = fs::normalize_path(&path);
		let canonical = if normalized.exists() {
			normalized.canonicalize().unwrap_or(normalized.clone())
		}
		else {
			normalized.clone()
		};
		let display = normalized.to_string_lossy().to_string();
		roots.push(
			RootConfig {
				path: normalized,
				path_canon: canonical,
				display,
				default: input.default.unwrap_or(false),
				immutable: input.immutable.clone(),
				deny: input.deny.clone(),
				allow: input.allow.clone(),
				workspace_parent: None,
			}
		);
	}
	Ok(roots)
}

fn finalize_roots(mut roots: Vec<RootConfig>, cwd: &Path, workspace_roots: &[RootConfig]) -> Result<(Vec<RootConfig>, PathBuf, PathBuf)> {
	let default_count = roots.iter()
		.filter(|root| root.default)
		.count();
	if default_count == 0 {
		let path_canon = cwd.canonicalize()?;
		if let Some(root) = roots.iter_mut().find(|root| root.path_canon == path_canon) {
			root.default = true;
		}
		else {
			roots.push(RootConfig {
				path: cwd.to_path_buf(),
				path_canon,
				display: cwd.to_string_lossy().into_owned(),
				default: true,
				immutable: Vec::new(),
				deny: Vec::new(),
				allow: Vec::new(),
				workspace_parent: None,
			});
		}
	}
	else if default_count > 1 {
		let mut saw_default = false;
		for root in &mut roots {
			if root.default {
				if !saw_default {
					saw_default = true;
				}
				else {
					root.default = false;
				}
			}
		}
		warn!("multiple default roots configured; using the first and clearing the rest");
	}
	if !workspace_roots.is_empty() {
		let mut deduped: Vec<RootConfig> = Vec::new();
		for root in roots {
			if let Some(existing) = deduped.iter_mut().find(|existing| existing.path_canon == root.path_canon) {
				existing.default |= root.default;
			}
			else {
				deduped.push(root);
			}
		}
		roots = deduped;
	}
	let default_root = roots.iter()
		.find(|root| root.default)
		.map(|root| root.path.clone())
		.ok_or_else(|| anyhow!("default root missing"))?;
	let default_root_canon = roots.iter()
		.find(|root| root.default)
		.map(|root| root.path_canon.clone())
		.ok_or_else(|| anyhow!("default root missing"))?;
	let configured_root_count = roots.len();
	for workspace_root in workspace_roots {
		if roots.iter().any(|root| root.path_canon == workspace_root.path_canon) {
			continue;
		}
		let mut root = workspace_root.clone();
		// An inherited child must not shadow the most specific configured ancestor.
		root.workspace_parent = roots[..configured_root_count].iter().enumerate()
			.filter(|(_, parent)| root.path_canon.starts_with(&parent.path_canon))
			.max_by_key(|(index, parent)| (parent.path_canon.components().count(), std::cmp::Reverse(*index)))
			.map(|(index, _)| index);
		roots.push(root);
	}
	Ok((roots, default_root, default_root_canon))
}

fn build_glob_set(patterns: &[String]) -> Result<Option<GlobSet>> {
	if patterns.is_empty() {
		return Ok(None);
	}
	let mut builder = GlobSetBuilder::new();
	for pattern in patterns {
		let glob = GlobBuilder::new(pattern)
			.literal_separator(true)
			.build()
			.map_err(|err| anyhow!("invalid glob {}: {}", pattern, err))?;
		builder.add(glob);
	}
	Ok(Some(builder.build().map_err(|err| anyhow!("invalid glob set: {}", err))?))
}

fn resolve_call_config(config: &Config, meta: &Value, tool: &str) -> Result<CallConfig> {
	let policy = meta.get("policy");
	let download = tool == "download_file";
	let mut roots = Vec::new();
	for root in &config.roots {
		roots.push(build_call_root(root)?);
	}
	if let Some(policy_value) = policy {
		let overrides = apply_policy_to_roots(&mut roots, policy_value, config)?;
		let review_on_apply = overrides.review_on_apply.unwrap_or(config.review_on_apply);
		let include_hidden = overrides.include_hidden.unwrap_or(config.include_hidden);
		return Ok(
			CallConfig {
				roots,
				canonical_policy_paths: !config.workspace_roots.is_empty(),
				default_root: config.default_root.clone(),
				allow_escape: false,
				allow_local_http_urls: overrides.allow_local_http_urls.unwrap_or(config.allow_local_http_urls),
				download_limits: overrides.download_limits,
				policy_active: true,
				denied_roots: if download { denied_roots_for_tool(config, tool, meta) } else { Vec::new() },
				find_limit: config.find_limit,
				include_hidden,
				search_max_bytes: config.search_max_bytes,
				search_summary_top: config.search_summary_top,
				read_max_bytes: config.read_max_bytes,
				read_max_line_bytes: config.read_max_line_bytes,
				image_max_bytes: config.image_max_bytes,
				image_batch_max_bytes: config.image_batch_max_bytes,
				pdf_max_bytes: config.pdf_max_bytes,
				pdf_batch_max_bytes: config.pdf_batch_max_bytes,
				video_max_bytes: config.video_max_bytes,
				video_batch_max_bytes: config.video_batch_max_bytes,
				audio_max_bytes: config.audio_max_bytes,
				audio_batch_max_bytes: config.audio_batch_max_bytes,
				review_on_apply,
				edit_ignore_whitespace: config.edit_ignore_whitespace
			}
		);
	}
	let denied_roots = denied_roots_for_tool(config, tool, meta);
	if !config.allow_escape && !download {
		for granted in allowed_roots_for_tool(config, tool, meta) {
			roots.push(
				CallRoot {
					path: granted.clone(),
					path_canon: granted.clone(),
					display: granted.to_string_lossy().to_string(),
					default: false,
					blocked: false,
					policy_immutable: Vec::new(),
					deny: Vec::new(),
					policy_allow: Vec::new(),
					immutable_set: None,
					policy_immutable_set: None,
					deny_set: None,
					allow_set: None,
					policy_allow_set: None,
					workspace_parent: None,
				}
			);
		}
	}
	Ok(
		CallConfig {
			roots,
			canonical_policy_paths: !config.workspace_roots.is_empty(),
			default_root: config.default_root.clone(),
			allow_escape: config.allow_escape,
			allow_local_http_urls: config.allow_local_http_urls,
			download_limits: config.download_limits,
			policy_active: false,
			denied_roots,
			find_limit: config.find_limit,
			include_hidden: config.include_hidden,
			search_max_bytes: config.search_max_bytes,
			search_summary_top: config.search_summary_top,
			read_max_bytes: config.read_max_bytes,
			read_max_line_bytes: config.read_max_line_bytes,
			image_max_bytes: config.image_max_bytes,
			image_batch_max_bytes: config.image_batch_max_bytes,
			pdf_max_bytes: config.pdf_max_bytes,
			pdf_batch_max_bytes: config.pdf_batch_max_bytes,
			video_max_bytes: config.video_max_bytes,
			video_batch_max_bytes: config.video_batch_max_bytes,
			audio_max_bytes: config.audio_max_bytes,
			audio_batch_max_bytes: config.audio_batch_max_bytes,
			review_on_apply: config.review_on_apply,
			edit_ignore_whitespace: config.edit_ignore_whitespace
		}
	)
}

fn build_call_root(root: &RootConfig) -> Result<CallRoot> {
	Ok(
		CallRoot {
			path: root.path.clone(),
			path_canon: root.path_canon.clone(),
			display: root.display.clone(),
			default: root.default,
			blocked: false,
			policy_immutable: Vec::new(),
			deny: root.deny.clone(),
			policy_allow: Vec::new(),
			immutable_set: build_glob_set(&root.immutable)?,
			policy_immutable_set: None,
			deny_set: build_glob_set(&root.deny)?,
			allow_set: build_glob_set(&root.allow)?,
			policy_allow_set: None,
			workspace_parent: root.workspace_parent,
		}
	)
}

#[derive(Default)]
struct PolicyOverrides {
	allow_local_http_urls: Option<bool>,
	download_limits: download::Limits,
	review_on_apply: Option<bool>,
	include_hidden: Option<bool>,
}

fn apply_policy_to_roots(roots: &mut [CallRoot], policy: &Value, config: &Config) -> Result<PolicyOverrides> {
	let obj = policy.as_object().ok_or_else(|| ProtocolError::new(-32602, "policy must be an object"))?;
	let mut policy_roots: Vec<RootInput> = Vec::new();
	let mut overrides = PolicyOverrides { download_limits: config.download_limits, ..PolicyOverrides::default() };
	for (key, value) in obj {
		match key.as_str() {
			"roots" => {
				policy_roots = parse_root_inputs(value, true)?;
			}
			"allow_local_http_urls" => {
				overrides.allow_local_http_urls = Some(value.as_bool().ok_or_else(|| ProtocolError::new(-32602, "allow_local_http_urls must be a boolean"))?);
			}
			"download_max_bytes" | "download_timeout_seconds" | "download_max_redirects" => {
				apply_download_limit(&mut overrides.download_limits, key, value)
					.map_err(|err| ProtocolError::new(-32602, err.to_string()))?;
			}
		"review_on_apply" => {
			overrides.review_on_apply = Some(value.as_bool().ok_or_else(|| ProtocolError::new(-32602, "review_on_apply must be a boolean"))?);
		}
		"include_hidden" => {
			overrides.include_hidden = Some(value.as_bool().ok_or_else(|| ProtocolError::new(-32602, "include_hidden must be a boolean"))?);
		}
		_ => return Err(ProtocolError::new(-32602, format!("unknown policy key: {}", key)).into()),
	}
	}
	let cwd = std::env::current_dir().unwrap_or_else(|_| config.default_root.clone());
	for policy_root in policy_roots {
		if policy_root.default.is_some() {
			return Err(ProtocolError::new(-32602, "policy roots must not include default").into());
		}
		let normalized = normalize_root_path(&policy_root.path, &cwd);
		let (index, _) = roots.iter()
			.enumerate()
			.find(|(_, root)| root.path_canon == normalized || root.path == normalized)
			.ok_or_else(|| ProtocolError::new(-32602, format!("policy root not found: {}", policy_root.path)))?;
		if let Some(blocked) = policy_root.blocked {
			if blocked {
				if roots[index].default {
					return Err(ProtocolError::new(-32602, "policy cannot block the default root").into());
				}
				roots[index].blocked = true;
			}
		}
		if !policy_root.immutable.is_empty() {
			roots[index].policy_immutable.extend(policy_root.immutable);
			roots[index].policy_immutable_set = build_glob_set(&roots[index].policy_immutable)?;
		}
		if !policy_root.deny.is_empty() {
			roots[index].deny.extend(policy_root.deny);
			roots[index].deny_set = build_glob_set(&roots[index].deny)?;
		}
		if !policy_root.allow.is_empty() {
			roots[index].policy_allow.extend(policy_root.allow);
			roots[index].policy_allow_set = build_glob_set(&roots[index].policy_allow)?;
		}
	}
	Ok(overrides)
}

fn normalize_root_path(path: &str, cwd: &PathBuf) -> PathBuf {
	let mut root_path = PathBuf::from(path);
	if !root_path.is_absolute() {
		root_path = cwd.join(root_path);
	}
	let normalized = fs::normalize_path(&root_path);
	if normalized.exists() {
		normalized.canonicalize().unwrap_or(normalized)
	}
	else {
		normalized
	}
}

fn tool_verb(tool: &str) -> Option<&'static str> {
	match tool {
		"list_roots" | "find_files" | "search_files" | "read_file" | "read_file_binary" | "read_multiple_files" | "read_multiple_files_binary" => Some("read"),
		"write_file" | "edit_file" | "move_file" | "delete_file" | "download_file" => Some("write"),
		_ => None,
	}
}

fn parse_scope_list(value: Option<&Value>) -> Vec<String> {
	match value {
		Some(Value::String(text)) => vec![text.to_string()],
		Some(Value::Array(items)) => items.iter()
			.filter_map(|item| item.as_str().map(|s| s.to_string()))
			.collect(),
		_ => Vec::new(),
	}
}

fn allowed_roots_for_tool(config: &Config, tool: &str, meta: &Value) -> Vec<PathBuf> {
	let Some(verb) = tool_verb(tool) else {
		return Vec::new();
	};
	let scopes = parse_scope_list(meta.get("allowed_scopes"));
	scopes.into_iter()
		.filter_map(|scope| parse_scope_root(config, &scope, verb))
		.collect()
}

fn denied_roots_for_tool(config: &Config, tool: &str, meta: &Value) -> Vec<PathBuf> {
	let Some(verb) = tool_verb(tool) else {
		return Vec::new();
	};
	let scopes = parse_scope_list(meta.get("denied_scopes"));
	scopes.into_iter()
		.filter_map(|scope| parse_scope_root(config, &scope, verb))
		.collect()
}

fn parse_scope_root(config: &Config, scope: &str, verb: &str) -> Option<PathBuf> {
	let mut parts = scope.splitn(3, ':');
	let scope_verb = parts.next()?;
	let scope_kind = parts.next()?;
	let scope_path = parts.next()?;
	if scope_verb != verb || scope_kind != "file" {
		return None;
	}
	if scope_path.trim().is_empty() {
		return None;
	}
	let path = PathBuf::from(scope_path);
	let absolute = if path.is_absolute() {
		path
	}
	else {
		config.default_root.join(path)
	};
	Some(fs::normalize_path(&absolute))
}

fn requested_scope_for_root(verb: &str, root_param: &str, default_root: &PathBuf) -> String {
	let path = PathBuf::from(root_param);
	let absolute = if path.is_absolute() {
		path
	}
	else {
		default_root.join(path)
	};
	let normalized = fs::normalize_path(&absolute);
	format!("{}:file:{}", verb, normalized.display())
}

fn requested_scope_for_path(verb: &str, path_param: &str, default_root: &PathBuf) -> String {
	let path = PathBuf::from(path_param);
	let absolute = if path.is_absolute() {
		path
	}
	else {
		default_root.join(path)
	};
	let normalized = fs::normalize_path(&absolute);
	let scope_root = if path_param.ends_with('/') {
		normalized
	}
	else {
		normalized.parent()
			.map(|parent| parent.to_path_buf())
			.unwrap_or(normalized)
	};
	format!("{}:file:{}", verb, scope_root.display())
}

fn build_roots_output(config: &CallConfig) -> Vec<Value> {
	let mut roots = BTreeSet::new();
	for root in &config.roots {
		if !root.blocked {
			roots.insert((root.display.clone(), root.default));
		}
	}
	roots.into_iter()
		.map(|(path, default)| {
			json!({
				"path": path,
				"default": default
			})
		})
		.collect()
}

fn relative_to_root(root: &Path, path: &Path) -> String {
	if let Ok(rel) = path.strip_prefix(root) {
		return rel.to_string_lossy().to_string();
	}
	let root_components: Vec<_> = root.components().collect();
	let path_components: Vec<_> = path.components().collect();
	let mut common = 0usize;
	while common < root_components.len()
		&& common < path_components.len()
		&& root_components[common] == path_components[common] {
		common += 1;
	}
	let mut rel = PathBuf::new();
	for _ in common..root_components.len() {
		rel.push("..");
	}
	for comp in &path_components[common..] {
		rel.push(comp.as_os_str());
	}
	let rel_str = rel.to_string_lossy().to_string();
	if rel_str.is_empty() {
		".".to_string()
	}
	else {
		rel_str
	}
}

struct ResolvedPath {
	absolute: PathBuf,
	root_index: Option<usize>,
}

fn resolve_path_for_call(call: &CallConfig, path_param: &str) -> Result<ResolvedPath> {
	let raw = PathBuf::from(path_param);
	let candidate = if raw.is_absolute() {
		raw
	}
	else {
		call.default_root.join(raw)
	};
	let normalized = fs::normalize_path(&candidate);
	let checked = if normalized.exists() {
		normalized.canonicalize().unwrap_or(normalized.clone())
	}
	else {
		normalized.clone()
	};
	if is_path_denied_by_scopes(&checked, &call.denied_roots) {
		return Err(DeniedScopeError.into());
	}
	let root_index = find_root_for_path(call, &checked);
	if root_index.is_none() {
		if !call.allow_escape {
			return Err(anyhow!("path outside root"));
		}
	}
	if let Some(index) = root_index {
		if !is_resolved_path_allowed(call, index, &checked, call.canonical_policy_paths) {
			return Err(anyhow!("path blocked by policy"));
		}
	}
	Ok(ResolvedPath {
		absolute: checked,
		root_index
	})
}

async fn download_file_tool(call: &CallConfig, args: &Value, preview: bool) -> Result<Value> {
	anyhow::ensure!(!preview, "download_file does not support preview");
	anyhow::ensure!(
		args.as_object().unwrap().keys().all(|key| matches!(
			key.as_str(),
			"url" | "destination_dir" | "filename" | "headers"
		)),
		"unknown download argument"
	);
	let raw = args
		.get("destination_dir")
		.and_then(Value::as_str)
		.filter(|path| !path.is_empty())
		.ok_or_else(|| anyhow!("destination_dir is required"))?;
	let raw = Path::new(raw);
	anyhow::ensure!(
		!raw.components().any(|part| part == Component::ParentDir)
			&& (raw.is_absolute()
				|| raw
					.components()
					.all(|part| matches!(part, Component::Normal(_) | Component::CurDir))),
		"invalid download directory"
	);
	let absolute = if raw.is_absolute() {
		raw.to_path_buf()
	}
	else {
		call.default_root.join(raw)
	};
	let absolute = fs::normalize_path(&absolute);
	let root = call
		.roots
		.iter()
		.filter_map(|root| {
			let base = if absolute.starts_with(&root.path) {
				&root.path
			}
			else {
				&root.path_canon
			};
			absolute
				.strip_prefix(base)
				.ok()
				.map(|relative| (root, relative, base.components().count()))
		})
		.max_by_key(|(_, _, depth)| *depth);
	let (root, relative, _) = root.ok_or_else(|| anyhow!("path outside root"))?;
	let destination = if relative.as_os_str().is_empty() {
		root.path_canon.clone()
	}
	else {
		root.path_canon.join(relative)
	};
	let check_path = |path: &Path| -> Result<()> {
		let requested = absolute.join(path.strip_prefix(&destination)?);
		if call
			.denied_roots
			.iter()
			.any(|denied| path.starts_with(denied) || requested.starts_with(denied))
		{
			return Err(DeniedScopeError.into());
		}
		for root in &call.roots {
			for relative in [
				path.strip_prefix(&root.path_canon),
				requested.strip_prefix(&root.path),
			]
			.into_iter()
			.flatten()
			{
				let configured_path = root.path.join(relative);
				if call
					.denied_roots
					.iter()
					.any(|denied| configured_path.starts_with(denied))
				{
					return Err(DeniedScopeError.into());
				}
				let relative = relative.to_string_lossy();
				anyhow::ensure!(
					!root.blocked && is_path_allowed(root, &relative),
					"path blocked by policy"
				);
				for ancestor in Path::new(relative.as_ref()).ancestors() {
					let ancestor = ancestor.to_string_lossy();
					anyhow::ensure!(
						!root
							.deny_set
							.as_ref()
							.is_some_and(|set| set.is_match(ancestor.as_ref())),
						"path blocked by policy"
					);
					anyhow::ensure!(
						!is_path_immutable(root, &ancestor),
						"path is immutable; write operations are not allowed"
					);
				}
			}
		}
		Ok(())
	};
	check_path(&destination)?;
	download::file(args, &destination, call.allow_local_http_urls, call.download_limits, check_path).await
}

fn ensure_writable_root(call: &CallConfig, resolved: &ResolvedPath) -> Result<()> {
	let Some(index) = resolved.root_index else {
		return Ok(());
	};
	if applicable_roots(call, index).any(|root| {
		let base = if call.canonical_policy_paths { &root.path_canon } else { &root.path };
		is_path_immutable(root, &relative_to_root(base, &resolved.absolute))
	}) {
		return Err(anyhow!("path is immutable; write operations are not allowed"));
	}
	Ok(())
}

fn is_path_immutable(root: &CallRoot, rel: &str) -> bool {
	if rel.is_empty() {
		return false;
	}
	if let Some(set) = &root.immutable_set {
		if set.is_match(rel) {
			return true;
		}
	}
	if let Some(set) = &root.policy_immutable_set {
		if set.is_match(rel) {
			return true;
		}
	}
	false
}

fn resolve_root_param(call: &CallConfig, root_param: &str) -> Result<(PathBuf, Option<usize>, String)> {
	let raw = PathBuf::from(root_param);
	let candidate = if raw.is_absolute() {
		raw
	}
	else {
		call.default_root.join(raw)
	};
	let normalized = fs::normalize_path(&candidate);
	let checked = if normalized.exists() {
		normalized.canonicalize().unwrap_or(normalized.clone())
	}
	else {
		normalized.clone()
	};
	if is_path_denied_by_scopes(&checked, &call.denied_roots) {
		return Err(DeniedScopeError.into());
	}
	let root_index = find_root_for_path(call, &checked);
	if root_index.is_none() {
		if !call.allow_escape {
			return Err(anyhow!("path outside root"));
		}
	}
	if let Some(index) = root_index {
		if !is_resolved_path_allowed(call, index, &checked, call.canonical_policy_paths) {
			return Err(anyhow!("root blocked by policy"));
		}
		let root_label = if std::path::Path::new(root_param).is_absolute() {
			root_param.to_string()
		}
		else {
			fs::normalize_relative(root_param)
		};
		return Ok((checked, Some(index), root_label));
	}
	let root_label = if std::path::Path::new(root_param).is_absolute() {
		root_param.to_string()
	}
	else {
		fs::normalize_relative(root_param)
	};
	Ok((checked, None, root_label))
}

fn is_path_denied_by_scopes(path: &PathBuf, denied_roots: &[PathBuf]) -> bool {
	denied_roots.iter().any(|root| path.starts_with(root))
}

fn find_root_for_path(call: &CallConfig, path: &Path) -> Option<usize> {
	let mut best: Option<(usize, usize)> = None;
	for (index, root) in call.roots
		.iter()
		.enumerate() {
		if path.starts_with(&root.path_canon) {
			// A blocked subtree must not fall back to a broader allowed root.
			if root.blocked {
				return Some(index);
			}
			let depth = root.path_canon
				.components()
				.count();
			if best.map(|(_, best_depth)| depth > best_depth).unwrap_or(true) {
				best = Some((index, depth));
			}
		}
	}
	best.map(|(index, _)| index)
}

fn is_path_allowed(root: &CallRoot, rel: &str) -> bool {
	if root.blocked {
		return false;
	}
	if rel.is_empty() {
		return true;
	}
	if let Some(set) = &root.deny_set {
		if set.is_match(rel) {
			return false;
		}
	}
	if let Some(set) = &root.allow_set {
		if !set.is_match(rel) {
			return false;
		}
	}
	if let Some(set) = &root.policy_allow_set {
		if !set.is_match(rel) {
			return false;
		}
	}
	true
}

fn applicable_roots(call: &CallConfig, index: usize) -> impl Iterator<Item = &CallRoot> {
	let root = &call.roots[index];
	std::iter::once(root).chain(root.workspace_parent.map(|parent| &call.roots[parent]))
}

fn is_resolved_path_allowed(call: &CallConfig, index: usize, path: &Path, canonical: bool) -> bool {
	applicable_roots(call, index).all(|root| {
		let base = if canonical { &root.path_canon } else { &root.path };
		is_path_allowed(root, &relative_to_root(base, path))
	})
}

fn is_walk_path_allowed(call: &CallConfig, root_index: Option<usize>, path: &Path, follow: bool) -> bool {
	let Some(index) = root_index else {
		return true;
	};
	if !is_resolved_path_allowed(call, index, path, true) {
		return false;
	}
	let allows = |path: &Path| {
		if let Some(index) = find_root_for_path(call, path) {
			is_resolved_path_allowed(call, index, path, true)
		}
		else {
			call.allow_escape
		}
	};
	if !allows(path) {
		return false;
	}
	if follow {
		match path.canonicalize() {
			Ok(path) => allows(&path),
			Err(err) => {
				tracing::debug!(%err, "could not resolve walk entry");
				false
			}
		}
	}
	else {
		true
	}
}

fn error_code(message: &str) -> &'static str {
	let lower = message.to_lowercase();
	if lower.contains("path is required") {
		"MISSING_PATH"
	}
	else if lower.contains("invalid path") {
		"INVALID_PATH"
	}
	else if lower.contains("pattern is required") {
		"MISSING_PATTERN"
	}
	else if lower.contains("content is required") {
		"MISSING_CONTENT"
	}
	else if lower.contains("find is required") {
		"MISSING_FIND"
	}
	else if lower.contains("replace is required") {
		"MISSING_REPLACE"
	}
	else if lower.contains("edits is required") {
		"MISSING_EDITS"
	}
	else if lower.contains("edits must be an array") {
		"INVALID_EDITS"
	}
	else if lower.contains("edits is empty") {
		"EMPTY_EDITS"
	}
	else if lower.contains("find text is empty") {
		"FIND_EMPTY"
	}
	else if lower.contains("find text not found") {
		"FIND_NOT_FOUND"
	}
	else if lower.contains("find text not unique") {
		"FIND_NOT_UNIQUE"
	}
	else if lower.contains("paths is required") {
		"MISSING_PATHS"
	}
	else if lower.contains("paths must be an array") {
		"INVALID_PATHS"
	}
	else if lower.contains("paths is empty") {
		"EMPTY_PATHS"
	}
	else if lower.contains("from is required") {
		"MISSING_FROM"
	}
	else if lower.contains("to is required") {
		"MISSING_TO"
	}
	else if lower.contains("target exists") {
		"TARGET_EXISTS"
	}
	else if lower.contains("cannot delete root") {
		"DELETE_ROOT_DENIED"
	}
	else if lower.contains("cannot move root") {
		"MOVE_ROOT_DENIED"
	}
	else if lower.contains("absolute paths not allowed") {
		"ABSOLUTE_PATH_NOT_ALLOWED"
	}
	else if lower.contains("path outside root") {
		"PATH_OUTSIDE_ROOT"
	}
	else if lower.contains("path blocked by policy") || lower.contains("root blocked by policy") {
		"PATH_BLOCKED"
	}
	else if lower.contains("path is immutable") {
		"PATH_IMMUTABLE"
	}
	else if lower.contains("mode must be overwrite") {
		"INVALID_MODE"
	}
	else if lower.contains("limit must be greater than 0") {
		"INVALID_LIMIT"
	}
	else if lower.contains("invalid glob") {
		"INVALID_GLOB"
	}
	else if lower.contains("invalid pattern") {
		"INVALID_PATTERN"
	}
	else if lower.contains("rg failed") {
		"RG_FAILED"
	}
	else if lower.contains("no such file") || lower.contains("not found") {
		"FILE_NOT_FOUND"
	}
	else if lower.contains("permission denied") {
		"PERMISSION_DENIED"
	}
	else if lower.contains("unsupported type") {
		"INVALID_TYPE"
	}
	else {
		"EXECUTION_ERROR"
	}
}

fn format_io_error(action: &str, path: &str, err: anyhow::Error) -> anyhow::Error {
	if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
		let reason = match io_err.kind() {
			std::io::ErrorKind::NotFound => "not found",
			std::io::ErrorKind::PermissionDenied => "permission denied",
			std::io::ErrorKind::InvalidInput => "invalid input",
			_ => "io error",
		};
		return anyhow!("{} {}: {}", action, path, reason);
	}
	anyhow!("{} {}: {}", action, path, err)
}

fn make_diff(existing: &str, updated: &str, rel_path: &str) -> String {
	let diff = similar::TextDiff::configure().algorithm(similar::Algorithm::Myers).diff_lines(existing, updated);
	diff.unified_diff()
		.context_radius(3)
		.header(&format!("a/{}", rel_path), &format!("b/{}", rel_path))
		.to_string()
}

fn review_index_html() -> &'static str {
	include_str!("../assets/diff.html")
}

fn tool_definitions(config: &Config) -> Vec<Value> {
	let mut tools = vec![
	json!({
		"name": "download_file",
		"description": "Download an HTTP(S) URL into an existing writable directory without replacing files.",
		"annotations": { "scopes": ["download:file"], "group": "filesystem", "intentTemplate": "Download a file into {destination_dir}" },
		"inputSchema": {
			"type": "object",
			"additionalProperties": false,
			"required": ["url", "destination_dir"],
			"properties": {
				"url": { "type": "string", "description": "Absolute HTTP(S) URL." },
				"destination_dir": { "type": "string", "description": "Existing directory in a configured writable root; relative to the default root." },
				"filename": { "type": "string", "description": "Optional single filename; otherwise use the final URL basename or unnamed." },
				"headers": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Optional safe HTTP request headers; dropped on cross-origin redirects." }
			}
		},
		"outputSchema": {
			"type": "object",
			"required": ["path", "filename", "bytes_written"],
			"properties": {
				"path": { "type": "string", "description": "Absolute path of the downloaded file." },
				"filename": { "type": "string" },
				"bytes_written": { "type": "integer", "minimum": 0 },
				"content_type": { "type": "string", "description": "Content-Type reported by the server, if present." }
			}
		}
	}),
	json!({
		"name": "list_roots",
		"description": "List configured roots",
		"annotations": {
                "scopes": ["read:file"],
                "group": "filesystem"
            },
		"inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
		"outputSchema": {
				"type": "object",
				"properties": {
					"roots": {
						"type": "array",
						"items": {
							"type": "object",
							"properties": {
								"path": { "type": "string", "description": "Absolute root path." },
								"default": { "type": "boolean", "description": "True when this is the default root used by relative paths." }
							},
							"required": ["path", "default"]
						}
					},
					"code": { "type": "string", "description": "Error code when isError is true." },
					"message": { "type": "string", "description": "Error message when isError is true." }
				}
			}
	}),
	json!({
		"name": "move_file",
		"description": "Move/rename a file or directory (fails if destination exists)",
		"annotations": {
				"scopes": ["write:file"],
				"group": "filesystem",
				"intentTemplate": "Move {from} to {to}"
			},
		"inputSchema": {
                "type": "object",
                "properties": {
                    "from": { "type": "string", "description": "Source path. Relative paths use the default root; absolute paths override when allowed." },
                    "to": { "type": "string", "description": "Destination path. Relative paths use the default root; absolute paths override when allowed." }
                },
                "required": ["from", "to"]
            },
		"outputSchema": {
				"type": "object",
				"properties": {
					"from": { "type": "string", "description": "Source path relative to the configured server root." },
					"to": { "type": "string", "description": "Destination path relative to the configured server root." },
					"code": { "type": "string", "description": "Error code when isError is true." },
					"message": { "type": "string", "description": "Error message when isError is true." }
				}
			}
	}),
	json!({
		"name": "delete_file",
		"description": "Delete files or directories recursively",
		"annotations": {
				"scopes": ["write:file"],
				"group": "filesystem",
				"intentTemplate": "Delete {paths}"
			},
		"inputSchema": {
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 1,
                        "description": "Paths to delete. Relative paths use the default root; absolute paths override when allowed."
                    }
                },
                "required": ["paths"]
            },
		"outputSchema": {
				"type": "object",
				"properties": {
					"deleted_count": { "type": "integer", "minimum": 0, "description": "Number of paths deleted successfully." },
					"failed_count": { "type": "integer", "minimum": 0, "description": "Number of paths that failed to delete." },
					"results": {
						"type": "array",
						"description": "Per-path delete outcome.",
						"items": {
							"type": "object",
							"properties": {
								"path": { "type": "string", "description": "Requested path or resolved relative path." },
								"status": { "type": "string", "enum": ["deleted", "failed"] },
								"code": { "type": "string", "description": "Error code for failed entries." },
								"message": { "type": "string", "description": "Detailed outcome message." }
							},
							"required": ["path", "status", "message"]
						}
					},
					"code": { "type": "string", "description": "Error code when isError is true." },
					"message": { "type": "string", "description": "Error message when isError is true." }
				}
			}
	}),
	json!({
		"name": "find_files",
		"description": "Find files with this fd compatible tool",
		"annotations": {
				"scopes": ["read:file"],
				"group": "filesystem",
				"intentTemplate": "Find files [matching {pattern}] [under {root}] [type {type}] [max depth {max_depth}] [exclude {exclude}] [limit {limit}]"
			},
		"inputSchema": {
				"type": "object",
				"properties": {
					"pattern": { "type": "string", "description": "Pattern to match against file names (or relative paths when full_path=true). Regex by default; if glob=true, this is interpreted as a glob. Default: '' (match all)." },
					"root": { "type": "string", "description": "Root directory. Relative paths use the default root; absolute paths override." },
					"type": { "type": "string", "enum": ["file", "dir", "symlink"], "description": "Filter by entry type." },
					"max_depth": { "type": "integer", "minimum": 0, "description": "Maximum directory depth to traverse from the request root." },
					"follow": { "type": "boolean", "description": "Follow symlinks during traversal." },
					"glob": { "type": "boolean", "description": "If true, interpret pattern as a glob instead of a regex (fd-style)." },
					"full_path": { "type": "boolean", "description": "If true, match against the relative path from the root instead of just the file name (fd --full-path). Example: with full_path=true, '*.yml' will NOT match '.github/workflows/foo.yml'; use '**/*.yml' instead." },
					"include_hidden": { "type": "boolean", "description": "Include hidden files and directories (overrides config/policy for this call)." },
					"case_sensitive": { "type": ["string", "boolean"], "description": "Case sensitivity: auto|true|false. auto uses smart-case." },
					"exclude": { "type": "array", "items": { "type": "string" }, "description": "Glob patterns to exclude from results." },
					"limit": { "type": "integer", "minimum": 1, "description": "Maximum number of results to return (>0). Overrides server default (200) if set." },
					"offset": { "type": "integer", "minimum": 0, "description": "Number of matching results to skip before returning results." }
				}
			},
		"outputSchema": {
				"type": "object",
				"properties": {
					"matches": { "type": "array", "items": { "type": "string" }, "description": "Matched paths relative to the request root. Directories end with '/'" },
					"pattern": { "type": "string", "description": "The pattern that was applied." },
					"root": { "type": "string", "description": "Normalized request root used for this search." },
					"count": { "type": "integer", "minimum": 0, "description": "Number of results returned in this response." },
					"offset": { "type": "integer", "minimum": 0, "description": "Number of matches skipped before returning results." },
					"limit": { "type": ["integer", "null"], "description": "Effective limit applied (null if unlimited)." },
					"truncated": { "type": "boolean", "description": "True when results were cut off because limit was reached." },
					"notice": { "type": "string", "description": "User-facing notice when output is truncated." },
					"code": { "type": "string", "description": "Error code when isError is true." },
					"message": { "type": "string", "description": "Error message when isError is true." }
				}
			}
	}),
	json!({
		"name": "search_files",
		"description": "Search file contents using ripgrep-compatible patterns",
		"annotations": {
				"scopes": ["read:file"],
				"group": "filesystem",
				"intentTemplate": "Search for {pattern} [in {root}] [with glob {glob}] [context {context}] [before {before_context}] [after {after_context}]"
			},
		"inputSchema": {
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Regex pattern to search for (ripgrep syntax)." },
                    "root": { "type": "string", "description": "Root directory. Relative paths use the default root; absolute paths override." },
                    "glob": { "type": "array", "items": { "type": "string" }, "description": "File globs to include or exclude (ripgrep --glob)." },
                    "include_hidden": { "type": "boolean", "description": "Include hidden files and directories (overrides config/policy for this call)." },
                    "case_sensitive": { "type": ["string", "boolean"], "description": "Case sensitivity: auto|true|false. auto uses smart-case." },
                    "before_context": { "type": "integer", "minimum": 0, "description": "Lines of context before each match." },
                    "after_context": { "type": "integer", "minimum": 0, "description": "Lines of context after each match." },
                    "context": { "type": "integer", "minimum": 0, "description": "Lines of context before and after each match (overrides before_context/after_context)." }
                },
                "required": ["pattern"]
            },
		"outputSchema": {
				"type": "object",
				"properties": {
					"files": {
						"type": "array",
						"description": "Per-file matches (full/reduced) or counts (summary).",
						"items": {
							"type": "object",
							"properties": {
								"path": { "type": "string", "description": "Path relative to the request root." },
								"matches": { "type": "array", "items": { "type": "string" }, "description": "Chunk strings with line numbers and match/context markers (full/reduced modes)." },
								"count": { "type": "integer", "minimum": 0, "description": "Match count for this file (summary mode)." }
							},
							"required": ["path"]
						}
					},
					"pattern": { "type": "string", "description": "The pattern that was searched." },
					"root": { "type": "string", "description": "Normalized request root used for this search." },
					"count": { "type": "integer", "minimum": 0, "description": "Number of files returned in this response." },
					"total_files": { "type": "integer", "minimum": 0, "description": "Total number of matched files before any reduction." },
					"total_matches": { "type": "integer", "minimum": 0, "description": "Total number of match chunks before any reduction." },
					"truncated": { "type": "boolean", "description": "True when output was reduced or summarized to fit size limits." },
					"mode": { "type": "string", "description": "Output mode: full, reduced, or summary." },
					"notice": { "type": "string", "description": "User-facing notice when output is truncated." },
					"code": { "type": "string", "description": "Error code when isError is true." },
					"message": { "type": "string", "description": "Error message when isError is true." }
				}
			}
	}),
	json!({
		"name": "read_file",
		"description": "Read text or signature-detected images, audio, MP4 and PDF as typed MCP content; SVG stays text. Binary byte limits are configurable.",
		"annotations": {
				"scopes": ["read:file"],
				"group": "filesystem",
				"intentTemplate": "Read {path} [from line {start_line}] [limit {limit}]"
			},
		"inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the file. Relative paths use the default root; absolute paths override when allowed." },
                    "start_line": { "type": "integer", "minimum": 1, "description": "1-based text line to start from. Default: 1. Not supported for binary media." },
                    "limit": { "type": "integer", "minimum": 0, "description": "Maximum text lines (0 = unlimited). Default: 200. Not supported for binary media." }
                },
                "required": ["path"]
            },
		"outputSchema": {
				"type": "object",
				"properties": {
					"path": { "type": "string", "description": "Path relative to the configured server root." },
				"content": { "type": "string", "description": "Raw text lines or base64 image/audio/video/PDF bytes." },
					"type": { "type": "string", "enum": ["text", "image", "audio", "video", "pdf"], "default": "text" },
					"mimeType": { "type": "string", "default": "text/plain" },
					"bytes_read": { "type": "integer", "minimum": 0 },
					"uri": { "type": "string", "description": "Percent-escaped file URI for video/PDF resources." },
					"count": { "type": "integer", "minimum": 0, "description": "Number of lines returned." },
					"total": { "type": "integer", "minimum": 0, "description": "Total number of lines in the file." },
					"start_line": { "type": "integer", "minimum": 1, "description": "1-based line number used for this response." },
					"truncated": { "type": "boolean", "description": "True when not all lines were returned." },
					"truncated_reason": { "type": "array", "items": { "type": "string" }, "description": "Reasons for truncation when truncated is true." },
					"code": { "type": "string", "description": "Error code when isError is true." },
					"message": { "type": "string", "description": "Error message when isError is true." }
				}
			}
	}),
	json!({
		"name": "read_multiple_files",
		"description": "Read text, images, audio, MP4 and PDF in order with independent per-file and batch byte limits; SVG stays text.",
		"annotations": {
				"scopes": ["read:file"],
				"group": "filesystem",
				"intentTemplate": "Read files [{paths.path} [from line {paths.start_line}] [limit {paths.limit}]]"
			},
		"inputSchema": {
                "type": "object",
                "properties": {
                    "paths": {
                        "type": "array",
                        "description": "List of files to read.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "path": { "type": "string", "description": "Path to the file. Relative paths use the default root; absolute paths override when allowed." },
                                "start_line": { "type": "integer", "minimum": 1, "description": "1-based text line to start from. Default: 1. Not supported for binary media." },
                                "limit": { "type": "integer", "minimum": 0, "description": "Maximum text lines (0 = unlimited). Default: 200. Not supported for binary media." }
                            },
                            "required": ["path"]
                        }
                    }
                },
                "required": ["paths"]
            },
		"outputSchema": {
				"type": "object",
				"properties": {
					"files": {
						"type": "array",
						"items": {
							"type": "object",
							"properties": {
								"path": { "type": "string", "description": "Path relative to the configured server root." },
						"content": { "type": "string", "description": "Raw text lines or base64 image/audio/video/PDF bytes." },
					"type": { "type": "string", "enum": ["text", "image", "audio", "video", "pdf"], "default": "text" },
					"mimeType": { "type": "string", "default": "text/plain" },
					"bytes_read": { "type": "integer", "minimum": 0 },
					"uri": { "type": "string", "description": "Percent-escaped file URI for video/PDF resources." },
								"count": { "type": "integer", "minimum": 0 },
								"total": { "type": "integer", "minimum": 0 },
								"start_line": { "type": "integer", "minimum": 1, "description": "1-based line number used for this response." },
								"truncated": { "type": "boolean" },
								"truncated_reason": { "type": "array", "items": { "type": "string" }, "description": "Reasons for truncation when truncated is true." },
								"code": { "type": "string", "description": "Error code when the file could not be read." }
							},
							"required": ["path"]
						}
					},
					"code": { "type": "string", "description": "Error code when isError is true." },
					"message": { "type": "string", "description": "Error message when isError is true." }
				}
			}
	}),
	json!({
		"name": "write_file",
		"description": "Use this tool only to append/prepend or overwrite a small file as a whole; prefer edit_file for targeted replacement",
		"annotations": {
				"scopes": ["write:file"],
				"priority": 0,
				"group": "filesystem",
				"preview": true,
				"intentTemplate": "Write to {path}"
			},
		"inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the file. Relative paths use the default root; absolute paths override when allowed." },
                    "content": { "type": "string", "description": "New file content to write or preview." },
                    "mode": { "type": "string", "enum": ["overwrite", "append", "prepend"], "description": "Write mode. Default: overwrite." }
                },
                "required": ["path", "content"]
            },
		"outputSchema": {
				"type": "object",
				"properties": {
					"path": { "type": "string", "description": "Path relative to the configured server root." },
					"bytes_written": { "type": "integer", "minimum": 0, "description": "Bytes written or previewed." },
					"bytes_total": { "type": "integer", "minimum": 0, "description": "Total bytes in the file after the operation." },
					"original": { "type": "string", "description": "Original file content before the write operation." },
					"diff": { "type": ["string", "null"], "description": "Unified diff between the original and new content." },
					"code": { "type": "string", "description": "Error code when isError is true." },
					"message": { "type": "string", "description": "Error message when isError is true." }
				}
			},
		"_meta": {
			"ui": {
				"resourceUri": REVIEW_RESOURCE_URI
			}
		}
	}),
	json!({
		"name": "edit_file",
		"description": "Replace exact matches in a file",
		"annotations": {
				"scopes": ["write:file"],
				"priority": 1,
				"group": "filesystem",
				"preview": true,
				"intentTemplate": "Edit {path}"
			},
		"inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to the file. Relative paths use the default root; absolute paths override when allowed." },
                    "edits": {
                        "type": "array",
                        "description": "List of exact find/replace edits to apply in order.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "find": { "type": "string", "description": "Exact text to find (must match exactly once)." },
                                "replace": { "type": "string", "description": "Replacement text." }
                            },
                            "required": ["find", "replace"]
                        }
                    }
                },
                "required": ["path", "edits"]
            },
		"outputSchema": {
				"type": "object",
				"properties": {
					"path": { "type": "string", "description": "Path relative to the configured server root." },
					"match_count": { "type": "integer", "minimum": 0, "description": "Number of matches found (must be 1)." },
					"original": { "type": "string", "description": "Original file content before the edit operation." },
					"diff": { "type": "string", "description": "Unified diff between the original and new content." },
					"code": { "type": "string", "description": "Error code when isError is true." },
					"message": { "type": "string", "description": "Error message when isError is true." }
				}
			},
		"_meta": {
			"ui": {
				"resourceUri": REVIEW_RESOURCE_URI
			}
		}
	})
	];
	if config.enable_binary_read_tools {
		tools.push(
			json!({
				"name": "read_file_binary",
				"description": "Read a file as base64-encoded bytes",
				"annotations": {
					"scopes": ["read:file"],
					"group": "filesystem",
					"intentTemplate": "Read bytes from {path} [offset {offset}] [limit {limit}]"
				},
				"inputSchema": {
					"type": "object",
					"properties": {
						"path": { "type": "string", "description": "Path to the file. Relative paths use the default root; absolute paths override when allowed." },
						"offset": { "type": "integer", "minimum": 0, "description": "0-based byte offset to start reading from. Default: 0." },
						"limit": { "type": "integer", "minimum": 0, "description": "Maximum number of bytes to return (0 = unlimited). Default: 0." }
					},
					"required": ["path"]
				},
				"outputSchema": {
					"type": "object",
					"properties": {
						"path": { "type": "string", "description": "Path relative to the configured server root." },
						"content_base64": { "type": "string", "description": "Base64-encoded bytes." },
						"bytes_read": { "type": "integer", "minimum": 0, "description": "Number of bytes returned." },
						"total_bytes": { "type": "integer", "minimum": 0, "description": "Total size of the file in bytes." },
						"offset": { "type": "integer", "minimum": 0, "description": "0-based byte offset used for this response." },
						"truncated": { "type": "boolean", "description": "True when not all requested/available bytes were returned." },
						"truncated_reason": { "type": "array", "items": { "type": "string" }, "description": "Reasons for truncation when truncated is true." },
						"code": { "type": "string", "description": "Error code when isError is true." },
						"message": { "type": "string", "description": "Error message when isError is true." }
					}
				}
			})
		);
		tools.push(
			json!({
				"name": "read_multiple_files_binary",
				"description": "Read multiple files as base64-encoded bytes (per-file output is capped)",
				"annotations": {
					"scopes": ["read:file"],
					"group": "filesystem",
					"intentTemplate": "Read bytes from files [{paths.path} [offset {paths.offset}] [limit {paths.limit}]]"
				},
				"inputSchema": {
					"type": "object",
					"properties": {
						"paths": {
							"type": "array",
							"description": "List of files to read.",
							"items": {
								"type": "object",
								"properties": {
									"path": { "type": "string", "description": "Path to the file. Relative paths use the default root; absolute paths override when allowed." },
									"offset": { "type": "integer", "minimum": 0, "description": "0-based byte offset to start reading from. Default: 0." },
									"limit": { "type": "integer", "minimum": 0, "description": "Maximum number of bytes to return (0 = unlimited). Default: 0." }
								},
								"required": ["path"]
							}
						}
					},
					"required": ["paths"]
				},
				"outputSchema": {
					"type": "object",
					"properties": {
						"files": {
							"type": "array",
							"items": {
								"type": "object",
								"properties": {
									"path": { "type": "string", "description": "Path relative to the configured server root." },
									"content_base64": { "type": "string", "description": "Base64-encoded bytes." },
									"bytes_read": { "type": "integer", "minimum": 0 },
					"uri": { "type": "string", "description": "Percent-escaped file URI for video/PDF resources." },
									"total_bytes": { "type": "integer", "minimum": 0 },
									"offset": { "type": "integer", "minimum": 0, "description": "0-based byte offset used for this response." },
									"truncated": { "type": "boolean" },
									"truncated_reason": { "type": "array", "items": { "type": "string" }, "description": "Reasons for truncation when truncated is true." },
									"code": { "type": "string", "description": "Error code when the file could not be read." },
									"message": { "type": "string", "description": "Error message when the file could not be read." }
								},
								"required": ["path"]
							}
						},
						"code": { "type": "string", "description": "Error code when isError is true." },
						"message": { "type": "string", "description": "Error message when isError is true." }
					}
				}
			})
		);
	}
	tools
}

async fn execute_tool(
	config: &Config,
	name: &str,
	arguments: &Value,
	meta: &Value) -> Result<ToolOutcome> {
	let params = arguments.as_object().ok_or_else(|| ProtocolError::new(-32602, "arguments must be an object"))?;
	let args = Value::Object(params.clone());
	let preview = parse_meta_preview(meta.get("preview"));
	let call_config = resolve_call_config(config, meta, name)?;
	let result = match name {
		"download_file" => run_tool(
			name,
			&call_config,
			None,
			|| async { download_file_tool(&call_config, &args, preview).await }
		).await,
		"list_roots" => run_tool(
			"list_roots",
			&call_config,
			None,
			|| async {
				let roots = build_roots_output(&call_config);
				Ok(json!({
					"roots": roots
				}))
			}
		).await,
		"search_files" => run_tool(
			"search_files",
			&call_config,
			None,
			|| async {
				let pattern = args.get("pattern")
					.and_then(Value::as_str)
					.ok_or_else(|| anyhow!("pattern is required"))?;
				let root_param = args.get("root")
					.and_then(Value::as_str)
					.unwrap_or(".");
				let (root_path, root_index, root_label) = resolve_root_param(&call_config, root_param)
					.map_err(
						|err| {
							if err.downcast_ref::<DeniedScopeError>().is_some() {
								return err;
							}
							if err.to_string().contains("path outside root")
								&& !call_config.allow_escape
								&& !call_config.policy_active {
								let scope = requested_scope_for_root("read", root_param, &config.default_root);
								return RequestedScopeError {
									scopes: vec![scope]
								}.into();
							}
							err
						}
					)?;
				if !root_path.exists() {
					return Err(anyhow!("root not found: {}", root_param));
				}
				let glob = args.get("glob")
					.and_then(Value::as_array)
					.map(
						|values| {
							values.iter()
								.filter_map(Value::as_str)
								.map(|value| value.to_string())
								.collect::<Vec<_>>()
						})
					.unwrap_or_default();
				let case_sensitive = parse_case_sensitivity(args.get("case_sensitive"))?;
				let include_hidden = args.get("include_hidden")
					.and_then(Value::as_bool)
					.unwrap_or(call_config.include_hidden);
				let before_context = args.get("before_context")
					.and_then(Value::as_u64)
					.map(|value| value as usize);
				let after_context = args.get("after_context")
					.and_then(Value::as_u64)
					.map(|value| value as usize);
				let context = args.get("context")
					.and_then(Value::as_u64)
					.map(|value| value as usize);
				let options = fs::SearchOptions {
					glob,
					case_sensitive,
					before_context,
					after_context,
					context,
					max_bytes: call_config.search_max_bytes,
					summary_top: call_config.search_summary_top,
					include_hidden
				};
				fs::rg_search(
					&root_path,
					&root_label,
					pattern,
					options,
					|path| is_walk_path_allowed(&call_config, root_index, path, false)
				).await
			}
		).await,
		"find_files" => run_tool(
			"find_files",
			&call_config,
			None,
			|| async {
				let pattern = args.get("pattern")
					.and_then(Value::as_str)
					.unwrap_or("");
				let root_param = args.get("root")
					.and_then(Value::as_str)
					.unwrap_or(".");
				let (root_path, root_index, root_label) = resolve_root_param(&call_config, root_param)
					.map_err(
						|err| {
							if err.downcast_ref::<DeniedScopeError>().is_some() {
								return err;
							}
							if err.to_string().contains("path outside root")
								&& !call_config.allow_escape
								&& !call_config.policy_active {
								let scope = requested_scope_for_root("read", root_param, &config.default_root);
								return RequestedScopeError {
									scopes: vec![scope]
								}.into();
							}
							err
						}
					)?;
				if !root_path.exists() {
					return Err(anyhow!("root not found: {}", root_param));
				}
				let file_type = args.get("type")
					.and_then(Value::as_str)
					.map(|value| value.to_string());
				let max_depth = args.get("max_depth")
					.and_then(Value::as_u64)
					.map(|value| value as usize);
				let follow = args.get("follow")
					.and_then(Value::as_bool)
					.unwrap_or(false);
				let glob = args.get("glob")
					.and_then(Value::as_bool)
					.unwrap_or(false);
				let full_path = args.get("full_path")
					.and_then(Value::as_bool)
					.unwrap_or(false);
				let include_hidden = args.get("include_hidden")
					.and_then(Value::as_bool)
					.unwrap_or(call_config.include_hidden);
				let case_sensitive = parse_case_sensitivity(args.get("case_sensitive"))?;
				let exclude = args.get("exclude")
					.and_then(Value::as_array)
					.map(
						|values| {
							values.iter()
								.filter_map(Value::as_str)
								.map(|value| value.to_string())
								.collect::<Vec<_>>()
						})
					.unwrap_or_default();
				let limit = if args.get("limit").is_some() {
					parse_limit(args.get("limit"))?
				}
				else {
					call_config.find_limit
				};
				let offset = args.get("offset")
					.and_then(Value::as_u64)
					.unwrap_or(0) as usize;
				let options = fs::FindOptions {
					file_type,
					max_depth,
					follow,
					glob,
					case_sensitive,
					exclude,
					full_path,
					include_hidden,
					limit,
					offset
				};
				fs::find(
					&root_path,
					&root_label,
					pattern,
					options,
					|path| is_walk_path_allowed(&call_config, root_index, path, follow)
				).await
			}
		).await,
		"read_file_binary" => run_tool(
			"read_file_binary",
			&call_config,
			None,
			|| async {
				let path = args.get("path")
					.and_then(Value::as_str)
					.ok_or_else(|| anyhow!("path is required"))?;
				let offset = args.get("offset")
					.and_then(Value::as_u64)
					.unwrap_or(0);
				let limit = parse_read_limit(args.get("limit"))?.unwrap_or(usize::MAX);
				let resolved = resolve_path_for_call(&call_config, path)
					.map_err(
						|err| {
							if err.downcast_ref::<DeniedScopeError>().is_some() {
								return err;
							}
							if err.to_string().contains("path outside root")
								&& !call_config.allow_escape
								&& !call_config.policy_active {
								let scope = requested_scope_for_path("read", path, &config.default_root);
								return RequestedScopeError {
									scopes: vec![scope]
								}.into();
							}
							anyhow!("invalid path {}: {}", path, err)
						}
					)?;
				let rel_path = match resolved.root_index {
					Some(index) => relative_to_root(&call_config.roots[index].path, &resolved.absolute),
					None => resolved.absolute
						.to_string_lossy()
						.to_string(),
				};
				let max_total = call_config.read_max_bytes.unwrap_or(usize::MAX);
				let data = fs::read_file_bytes(
					&resolved.absolute,
					offset,
					limit,
					max_total
				).await.map_err(|err| format_io_error("read", &rel_path, err))?;
				Ok(
					json!({
						"path": rel_path,
						"content_base64": data.get("content_base64").cloned().unwrap_or(Value::Null),
						"bytes_read": data.get("bytes_read").cloned().unwrap_or(Value::Null),
						"total_bytes": data.get("total_bytes").cloned().unwrap_or(Value::Null),
						"offset": data.get("offset").cloned().unwrap_or(Value::Null),
						"truncated": data.get("truncated").cloned().unwrap_or(Value::Null),
						"truncated_reason": data.get("truncated_reason").cloned().unwrap_or(Value::Null),
						"code": data.get("code").cloned().unwrap_or(Value::Null)
					})
				)
			}
		).await,
		"read_file" => run_tool(
			"read_file",
			&call_config,
			None,
			|| async {
				let path = args.get("path")
					.and_then(Value::as_str)
					.ok_or_else(|| anyhow!("path is required"))?;
				let start_line = args.get("start_line")
					.and_then(Value::as_u64)
					.unwrap_or(1) as usize;
				let limit = parse_read_limit(args.get("limit"))?.unwrap_or(200);
				let resolved = resolve_path_for_call(&call_config, path)
					.map_err(
						|err| {
							if err.downcast_ref::<DeniedScopeError>().is_some() {
								return err;
							}
							if err.to_string().contains("path outside root")
								&& !call_config.allow_escape
								&& !call_config.policy_active {
								let scope = requested_scope_for_path("read", path, &config.default_root);
								return RequestedScopeError {
									scopes: vec![scope]
								}.into();
							}
							anyhow!("invalid path {}: {}", path, err)
						}
					)?;
				let rel_path = match resolved.root_index {
					Some(index) => relative_to_root(&call_config.roots[index].path, &resolved.absolute),
					None => resolved.absolute
						.to_string_lossy()
						.to_string(),
				};
				let max_total = call_config.read_max_bytes.unwrap_or(usize::MAX);
				let max_line = call_config.read_max_line_bytes.unwrap_or(usize::MAX);
				let data = fs::read_image_or_text(
					&resolved.absolute,
					start_line,
					limit,
					max_total,
					max_line,
					args.get("start_line").is_some() || args.get("limit").is_some(),
					call_config.image_max_bytes,
					call_config.image_max_bytes,
					[ (call_config.audio_max_bytes, call_config.audio_max_bytes), (call_config.video_max_bytes, call_config.video_max_bytes), (call_config.pdf_max_bytes, call_config.pdf_max_bytes) ]
									).await.map_err(|err| format_io_error("read", &rel_path, err))?;
				let mut output = json!({
						"path": rel_path,
						"type": data.get("type").cloned().unwrap_or(json!("text")),
						"mimeType": data.get("mimeType").cloned().unwrap_or(json!("text/plain")),
						"bytes_read": data.get("bytes_read").cloned().unwrap_or(Value::Null),
						"content": data.get("content").cloned().unwrap_or(Value::Null),
						"count": data.get("count").cloned().unwrap_or(Value::Null),
						"total": data.get("total").cloned().unwrap_or(Value::Null),
						"start_line": data.get("start_line").cloned().unwrap_or(Value::Null),
						"truncated": data.get("truncated").cloned().unwrap_or(Value::Null),
						"truncated_reason": data.get("truncated_reason").cloned().unwrap_or(Value::Null),
						"code": data.get("code").cloned().unwrap_or(Value::Null)
					});
				if matches!(data.get("type").and_then(Value::as_str), Some("video" | "pdf")) { output["uri"] = json!(media_file_uri(&resolved.absolute)); }
				if matches!(data.get("type").and_then(Value::as_str), Some("image" | "audio" | "video" | "pdf")) {
					for key in ["count", "total", "start_line", "truncated", "truncated_reason", "code"] { output.as_object_mut().unwrap().remove(key); }
				}
				else { output.as_object_mut().unwrap().remove("bytes_read"); }
				Ok(output)
			}
		).await,
		"read_multiple_files_binary" => run_tool(
			"read_multiple_files_binary",
			&call_config,
			None,
			|| async {
				let paths = args.get("paths").ok_or_else(|| anyhow!("paths is required"))?.as_array()
					.ok_or_else(|| anyhow!("paths must be an array"))?;
				if paths.is_empty() {
					return Err(anyhow!("paths is empty"));
				}
				let max_total = call_config.read_max_bytes.unwrap_or(usize::MAX);
				let per_file = if max_total == usize::MAX {
					usize::MAX
				}
				else {
					max_total / paths.len().max(1)
				};
				let mut files = Vec::new();
				let mut requested_scopes = Vec::new();
				for path_value in paths {
					let (path, offset, limit) = if let Some(obj) = path_value.as_object() {
						let path = match obj.get("path").and_then(Value::as_str) {
							Some(value) => value,
							None => continue,
						};
						let offset = obj.get("offset")
							.and_then(Value::as_u64)
							.unwrap_or(0);
						let limit = parse_read_limit(obj.get("limit"))?.unwrap_or(usize::MAX);
						(path, offset, limit)
					}
					else {
						continue;
					};
					let resolved = match resolve_path_for_call(&call_config, path) {
						Ok(resolved) => resolved,
						Err(err) => {
							if err.downcast_ref::<DeniedScopeError>().is_some() {
								return Err(err);
							}
							if err.to_string().contains("path outside root")
								&& !call_config.allow_escape
								&& !call_config.policy_active {
								requested_scopes.push(requested_scope_for_path("read", path, &config.default_root));
							}
							let rel_path = relative_to_root(&call_config.default_root, &PathBuf::from(path));
							files.push(json!({
								"path": rel_path,
								"code": "INVALID_PATH"
							}));
							continue;
						}
					};
					let rel_path = match resolved.root_index {
						Some(index) => relative_to_root(&call_config.roots[index].path, &resolved.absolute),
						None => resolved.absolute
							.to_string_lossy()
							.to_string(),
					};
					match fs::read_file_bytes(
						&resolved.absolute,
						offset,
						limit.min(per_file),
						per_file
					).await {
						Ok(data) => {
							files.push(
								json!({
									"path": rel_path,
									"content_base64": data.get("content_base64").cloned().unwrap_or(Value::Null),
									"bytes_read": data.get("bytes_read").cloned().unwrap_or(Value::Null),
									"total_bytes": data.get("total_bytes").cloned().unwrap_or(Value::Null),
									"offset": data.get("offset").cloned().unwrap_or(Value::Null),
									"truncated": data.get("truncated").cloned().unwrap_or(Value::Null),
									"truncated_reason": data.get("truncated_reason").cloned().unwrap_or(Value::Null),
									"code": data.get("code").cloned().unwrap_or(Value::Null)
								})
							);
						}
						Err(err) => {
							let code = if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
								if io_err.kind() == std::io::ErrorKind::NotFound {
									"FILE_NOT_FOUND"
								}
								else if io_err.kind() == std::io::ErrorKind::PermissionDenied {
									"PERMISSION_DENIED"
								}
								else {
									"EXECUTION_ERROR"
								}
							}
							else {
								"EXECUTION_ERROR"
							};
							files.push(json!({
								"path": rel_path,
								"code": code
							}));
						}
					}
				}
				if !requested_scopes.is_empty() {
					return Err(RequestedScopeError { scopes: requested_scopes }.into());
				}
				Ok(json!({
					"files": files
				}))
			}
		).await,
		"read_multiple_files" => run_tool(
			"read_multiple_files",
			&call_config,
			None,
			|| async {
				let paths = args.get("paths").ok_or_else(|| anyhow!("paths is required"))?.as_array()
					.ok_or_else(|| anyhow!("paths must be an array"))?;
				if paths.is_empty() {
					return Err(anyhow!("paths is empty"));
				}
				let max_total = call_config.read_max_bytes.unwrap_or(usize::MAX);
				let max_line = call_config.read_max_line_bytes.unwrap_or(usize::MAX);
				let per_file = if max_total == usize::MAX {
					usize::MAX
				}
				else {
					max_total / paths.len().max(1)
				};
				let mut files = Vec::new();
				let mut requested_scopes = Vec::new();
				let mut image_remaining = call_config.image_batch_max_bytes;
				let mut media_remaining = [call_config.audio_batch_max_bytes, call_config.video_batch_max_bytes, call_config.pdf_batch_max_bytes];
				for path_value in paths {
					let line_selection = path_value.as_object().map(|obj| obj.contains_key("start_line") || obj.contains_key("limit")).unwrap_or(false);
					let (path, start_line, limit) = if let Some(value) = path_value.as_str() {
						(value, 1usize, 200usize)
					}
					else if let Some(obj) = path_value.as_object() {
						let path = match obj.get("path").and_then(Value::as_str) {
							Some(value) => value,
							None => continue,
						};
						let start_line = obj.get("start_line")
							.and_then(Value::as_u64)
							.unwrap_or(1) as usize;
						let limit = parse_read_limit(obj.get("limit"))?.unwrap_or(200);
						(path, start_line, limit)
					}
					else {
						continue;
					};
					let resolved = match resolve_path_for_call(&call_config, path) {
						Ok(resolved) => resolved,
						Err(err) => {
							if err.downcast_ref::<DeniedScopeError>().is_some() {
								return Err(err);
							}
							if err.to_string().contains("path outside root")
								&& !call_config.allow_escape
								&& !call_config.policy_active {
								requested_scopes.push(requested_scope_for_path("read", path, &config.default_root));
							}
							let rel_path = relative_to_root(&call_config.default_root, &PathBuf::from(path));
							files.push(json!({
								"path": rel_path,
								"code": "INVALID_PATH"
							}));
							continue;
						}
					};
					let rel_path = match resolved.root_index {
						Some(index) => relative_to_root(&call_config.roots[index].path, &resolved.absolute),
						None => resolved.absolute
							.to_string_lossy()
							.to_string(),
					};
					match fs::read_image_or_text(
						&resolved.absolute,
						start_line,
						limit,
						per_file,
						max_line,
						line_selection,
						call_config.image_max_bytes,
						image_remaining,
						[ (call_config.audio_max_bytes, media_remaining[0]), (call_config.video_max_bytes, media_remaining[1]), (call_config.pdf_max_bytes, media_remaining[2]) ]
											).await {
						Ok(data) => {
							if let Some(index) = ["audio", "video", "pdf"].iter().position(|kind| data.get("type").and_then(Value::as_str) == Some(*kind)) {
								media_remaining[index] = media_remaining[index].saturating_sub(data.get("bytes_read").and_then(Value::as_u64).unwrap_or(0) as usize);
							}
							if data.get("type").and_then(Value::as_str) == Some("image") {
								image_remaining = image_remaining.saturating_sub(data.get("bytes_read").and_then(Value::as_u64).unwrap_or(0) as usize);
							}
							let mut output = json!({
									"path": rel_path,
									"type": data.get("type").cloned().unwrap_or(json!("text")),
									"mimeType": data.get("mimeType").cloned().unwrap_or(json!("text/plain")),
									"bytes_read": data.get("bytes_read").cloned().unwrap_or(Value::Null),
									"content": data.get("content").cloned().unwrap_or(Value::Null),
									"count": data.get("count").cloned().unwrap_or(Value::Null),
									"total": data.get("total").cloned().unwrap_or(Value::Null),
									"start_line": data.get("start_line").cloned().unwrap_or(Value::Null),
									"truncated": data.get("truncated").cloned().unwrap_or(Value::Null),
									"truncated_reason": data.get("truncated_reason").cloned().unwrap_or(Value::Null),
									"code": data.get("code").cloned().unwrap_or(Value::Null)
								});
							if matches!(data.get("type").and_then(Value::as_str), Some("video" | "pdf")) { output["uri"] = json!(media_file_uri(&resolved.absolute)); }
							if matches!(data.get("type").and_then(Value::as_str), Some("image" | "audio" | "video" | "pdf")) {
								for key in ["count", "total", "start_line", "truncated", "truncated_reason", "code"] { output.as_object_mut().unwrap().remove(key); }
							}
							else { output.as_object_mut().unwrap().remove("bytes_read"); }
							files.push(output);
						}
						Err(err) => {
							let code = if let Some(io_err) = err.downcast_ref::<std::io::Error>() {
								if io_err.kind() == std::io::ErrorKind::NotFound {
									"FILE_NOT_FOUND"
								}
								else if io_err.kind() == std::io::ErrorKind::PermissionDenied {
									"PERMISSION_DENIED"
								}
								else {
									"EXECUTION_ERROR"
								}
							}
							else if err.to_string().contains("line selection") { "INVALID_ARGUMENT" }
							else if err.to_string().contains("exceeds read limit") { if err.to_string().starts_with("image") { "IMAGE_TOO_LARGE" } else { "MEDIA_TOO_LARGE" } }
							else if err.to_string().contains("image") { "UNSUPPORTED_IMAGE" }
							else { "UNSUPPORTED_MEDIA" };
							files.push(json!({
								"path": rel_path,
								"code": code,
							"message": err.to_string()
						}));
						}
					}
				}
				if !requested_scopes.is_empty() && !call_config.allow_escape && !call_config.policy_active {
					return Err(RequestedScopeError {
						scopes: requested_scopes
					}.into());
				}
				Ok(json!({
					"files": files
				}))
			}
		).await,
		"move_file" => run_tool(
			"move_file",
			&call_config,
			None,
			|| async {
				let from = args.get("from")
					.and_then(Value::as_str)
					.ok_or_else(|| anyhow!("from is required"))?;
				let to = args.get("to")
					.and_then(Value::as_str)
					.ok_or_else(|| anyhow!("to is required"))?;
				let resolved_from = resolve_path_for_call(&call_config, from)
					.map_err(
						|err| {
							if err.downcast_ref::<DeniedScopeError>().is_some() {
								return err;
							}
							if err.to_string().contains("path outside root")
								&& !call_config.allow_escape
								&& !call_config.policy_active {
								let scope = requested_scope_for_path("write", from, &config.default_root);
								return RequestedScopeError {
									scopes: vec![scope]
								}.into();
							}
							anyhow!("invalid path {}: {}", from, err)
						}
					)?;
				ensure_writable_root(&call_config, &resolved_from)?;
				let resolved_to = resolve_path_for_call(&call_config, to)
					.map_err(
						|err| {
							if err.downcast_ref::<DeniedScopeError>().is_some() {
								return err;
							}
							if err.to_string().contains("path outside root")
								&& !call_config.allow_escape
								&& !call_config.policy_active {
								let scope = requested_scope_for_path("write", to, &config.default_root);
								return RequestedScopeError {
									scopes: vec![scope]
								}.into();
							}
							anyhow!("invalid path {}: {}", to, err)
						}
					)?;
				ensure_writable_root(&call_config, &resolved_to)?;
				if call_config.roots
					.iter()
					.any(
						|root| resolved_from.absolute == root.path_canon || resolved_to.absolute == root.path_canon
					) {
					return Err(anyhow!("cannot move root"));
				}
				let rel_from = match resolved_from.root_index {
					Some(index) => relative_to_root(&call_config.roots[index].path, &resolved_from.absolute),
					None => resolved_from.absolute
						.to_string_lossy()
						.to_string(),
				};
				let rel_to = match resolved_to.root_index {
					Some(index) => relative_to_root(&call_config.roots[index].path, &resolved_to.absolute),
					None => resolved_to.absolute
						.to_string_lossy()
						.to_string(),
				};
				fs::move_path(&resolved_from.absolute, &resolved_to.absolute).await.map_err(|err| format_io_error("move", &rel_from, err))?;
				Ok(json!({
					"from": rel_from, "to": rel_to
				}))
			}
		).await,
		"delete_file" => {
			let paths = match args.get("paths").and_then(Value::as_array) {
				Some(paths) => paths,
				None => return Ok(run_tool(
					"delete_file",
					&call_config,
					None,
					|| async { Err(anyhow!("paths is required")) }
				).await)
			};
			if paths.is_empty() {
				return Ok(run_tool(
					"delete_file",
					&call_config,
					None,
					|| async { Err(anyhow!("paths must not be empty")) }
				).await);
			}
			let mut results = Vec::with_capacity(paths.len());
			let mut requested_scopes = Vec::new();
			let mut deleted_count = 0_u64;
			let mut failed_count = 0_u64;
			for value in paths {
				let Some(path) = value.as_str() else {
					return Ok(
						run_tool(
							"delete_file",
							&call_config,
							None,
							|| async { Err(anyhow!("paths must contain only strings")) }
						).await
					);
				};
				let outcome = async {
					let resolved = resolve_path_for_call(&call_config, path)
						.map_err(
							|err| {
								if err.downcast_ref::<DeniedScopeError>().is_some() {
									return err;
								}
								if err.to_string().contains("path outside root")
									&& !call_config.allow_escape
									&& !call_config.policy_active {
									let scope = requested_scope_for_path("write", path, &config.default_root);
									return RequestedScopeError {
										scopes: vec![scope]
									}.into();
								}
								anyhow!("invalid path {}: {}", path, err)
							}
						)?;
					ensure_writable_root(&call_config, &resolved)?;
					if call_config.roots
						.iter()
						.any(|root| resolved.absolute == root.path_canon) {
						return Err(anyhow!("cannot delete root"));
					}
					let rel_path = match resolved.root_index {
						Some(index) => relative_to_root(&call_config.roots[index].path, &resolved.absolute),
						None => resolved.absolute
							.to_string_lossy()
							.to_string(),
					};
					fs::delete_path(&resolved.absolute).await.map_err(|err| format_io_error("delete", &rel_path, err))?;
					Ok(rel_path)
				}.await;
				match outcome {
					Ok(rel_path) => {
						deleted_count += 1;
						results.push(json!({
							"path": rel_path,
							"status": "deleted",
							"message": "Deleted"
						}));
					}
					Err(err) => {
						failed_count += 1;
						if let Some(scope_error) = err.downcast_ref::<RequestedScopeError>() {
							requested_scopes.extend(scope_error.scopes
								.iter()
								.cloned());
						}
						let message = err.to_string();
						let code = error_code(&message);
						results.push(json!({
							"path": path,
							"status": "failed",
							"code": code,
							"message": message
						}));
					}
				}
			}
			let structured = json!({
				"deleted_count": deleted_count,
				"failed_count": failed_count,
				"results": results
			});
			if failed_count > 0 {
				let mut meta = serde_json::Map::new();
				meta.insert(
					"displayMessage".to_string(),
					Value::String(format!("Delete finished: {} succeeded, {} failed", deleted_count, failed_count))
				);
				if !requested_scopes.is_empty() {
					meta.insert("requested_scopes".to_string(), json!(requested_scopes));
				}
				ToolOutcome {
					value: json!({
						"isError": true,
						"structuredContent": {
							"code": "PARTIAL_DELETE_FAILED",
							"message": format!("Delete finished: {} succeeded, {} failed", deleted_count, failed_count),
							"deleted_count": deleted_count,
							"failed_count": failed_count,
							"results": structured.get("results").cloned().unwrap_or_else(|| json!([]))
						},
						"content": [
							{
								"type": "text",
								"text": serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string())
							}
						],
						"_meta": Value::Object(meta.clone())
					}),
					meta: Some(Value::Object(meta))
				}
			}
			else {
				run_tool(
					"delete_file",
					&call_config,
					None,
					|| async { Ok(structured) }
				).await
			}
		},
		"write_file" => run_tool(
			"write_file",
			&call_config,
			Some(preview),
			|| async {
				let path = args.get("path")
					.and_then(Value::as_str)
					.ok_or_else(|| anyhow!("path is required"))?;
				let content = args.get("content")
					.and_then(Value::as_str)
					.ok_or_else(|| anyhow!("content is required"))?;
				let mode = args.get("mode")
					.and_then(Value::as_str)
					.unwrap_or("overwrite");
				let apply = !preview;
				let resolved = resolve_path_for_call(&call_config, path)
					.map_err(
						|err| {
							if err.downcast_ref::<DeniedScopeError>().is_some() {
								return err;
							}
							if err.to_string().contains("path outside root")
								&& !call_config.allow_escape
								&& !call_config.policy_active {
								let scope = requested_scope_for_path("write", path, &config.default_root);
								return RequestedScopeError {
									scopes: vec![scope]
								}.into();
							}
							anyhow!("invalid path {}: {}", path, err)
						}
					)?;
				ensure_writable_root(&call_config, &resolved)?;
				let rel_path = match resolved.root_index {
					Some(index) => relative_to_root(&call_config.roots[index].path, &resolved.absolute),
					None => resolved.absolute
						.to_string_lossy()
						.to_string(),
				};
				let data = fs::write_file(
					&resolved.absolute,
					content,
					mode,
					apply
				).await.map_err(|err| format_io_error("write", &rel_path, err))?;
				let before = data.get("before")
					.and_then(Value::as_str)
					.unwrap_or("");
				let after = data.get("after")
					.and_then(Value::as_str)
					.unwrap_or("");
				let before_bytes = before.as_bytes().len();
				let after_bytes = after.as_bytes().len();
				let bytes_written = if mode == "overwrite" {
					after_bytes
				}
				else {
					after_bytes.saturating_sub(before_bytes)
				};
				let structured = json!({
					"path": rel_path,
					"bytes_written": bytes_written,
					"bytes_total": after_bytes,
					"mode": mode,
					"original": before,
					"new": after,
					"diff": data.get("diff").cloned().unwrap_or(Value::Null)
				});
				let should_review = preview || call_config.review_on_apply;
				if should_review {}
				Ok(structured)
			}
		).await,
		"edit_file" => run_tool(
			"edit_file",
			&call_config,
			Some(preview),
			|| async { edit_file_tool(&call_config, &args, preview, &config.default_root).await }
		).await,
		_ => return Err(ProtocolError::new(-32601, "unknown tool").into()),
	};
	Ok(result)
}

fn parse_case_sensitivity(value: Option<&Value>) -> Result<fs::CaseSensitivity> {
	let Some(value) = value else {
		return Ok(fs::CaseSensitivity::Auto);
	};
	if let Some(boolean) = value.as_bool() {
		return Ok(if boolean {
			fs::CaseSensitivity::Sensitive
		}
		else {
			fs::CaseSensitivity::Insensitive
		});
	}
	let text = value.as_str().ok_or_else(|| anyhow!("case_sensitive must be bool or string"))?;
	match text.to_lowercase().as_str() {
		"auto" => Ok(fs::CaseSensitivity::Auto),
		"true" | "sensitive" => Ok(fs::CaseSensitivity::Sensitive),
		"false" | "insensitive" => Ok(fs::CaseSensitivity::Insensitive),
		_ => Err(anyhow!("case_sensitive must be auto|true|false")),
	}
}

fn parse_limit(value: Option<&Value>) -> Result<Option<usize>> {
	let Some(value) = value else {
		return Ok(None);
	};
	let limit = value.as_u64().ok_or_else(|| anyhow!("limit must be a positive integer"))?;
	if limit == 0 {
		return Ok(None);
	}
	Ok(Some(limit as usize))
}

fn parse_read_limit(value: Option<&Value>) -> Result<Option<usize>> {
	let Some(value) = value else {
		return Ok(None);
	};
	let limit = value.as_u64().ok_or_else(|| anyhow!("limit must be a non-negative integer"))?;
	if limit == 0 {
		return Ok(Some(usize::MAX));
	}
	Ok(Some(limit as usize))
}

fn parse_usize(value: &str, label: &str) -> Result<usize> {
	value.trim().parse::<usize>().map_err(|_| anyhow!("{} must be a non-negative integer", label))
}

fn parse_find_limit(value: &str, label: &str) -> Result<Option<usize>> {
	let parsed = parse_usize(value, label)?;
	if parsed == 0 {
		return Ok(None);
	}
	Ok(Some(parsed))
}

fn parse_byte_limit(value: &str, label: &str) -> Result<Option<usize>> {
	let parsed = parse_usize(value, label)?;
	if parsed == 0 {
		return Ok(None);
	}
	Ok(Some(parsed))
}

fn parse_positive_limit(value: &str, label: &str) -> Result<usize> {
	let limit = parse_usize(value, label)?;
	if limit == 0 {
		return Err(anyhow!("{} must be a positive integer (bytes); zero is not unlimited", label));
	}
	Ok(limit)
}

fn parse_bool(value: &str, label: &str) -> Result<bool> {
	let value = value.trim().to_lowercase();
	match value.as_str() {
		"1" | "true" | "yes" | "on" => Ok(true),
		"0" | "false" | "no" | "off" => Ok(false),
		_ => Err(anyhow!("{} must be a boolean", label)),
	}
}

fn extract_tool_name(method: &str, params: &Value) -> Option<String> {
	if method != "tools/call" {
		return None;
	}
	params.get("name")
		.and_then(Value::as_str)
		.map(|value| value.to_string())
}

fn extract_request_root(method: &str, params: &Value) -> Option<String> {
	if method != "tools/call" {
		return None;
	}
	let name = params.get("name").and_then(Value::as_str)?;
	let args = params.get("arguments")?;
	match name {
		"find_files" | "search_files" => args.get("root")
			.and_then(Value::as_str)
			.map(|value| value.to_string()),
		_ => None,
	}
}

fn record_result(span: &Span, result: &Value) {
	let response_bytes = serde_json::to_string(result).map(|value| value.as_bytes().len() as u64).ok();
	if let Some(bytes) = response_bytes {
		span.record("mcp.response_bytes", bytes);
	}
	let is_error = result.get("isError")
		.and_then(Value::as_bool)
		.unwrap_or(false);
	span.record("mcp.is_error", is_error);
	if let Some(code) = result.get("structuredContent")
		.and_then(|value| value.get("code"))
		.and_then(Value::as_str) {
		span.record("mcp.error_code", code);
	}
	if let Some(mode) = result.get("structuredContent")
		.and_then(|value| value.get("mode"))
		.and_then(Value::as_str) {
		span.record("mcp.mode", mode);
	}
	if let Some(count) = result.get("structuredContent")
		.and_then(|value| value.get("count"))
		.and_then(Value::as_u64) {
		span.record("mcp.count", count);
	}
}

async fn write_response(writer: &mut io::BufWriter<io::Stdout>, resp: Response) -> Result<()> {
	let line = serde_json::to_string(&resp)?;
	writer.write_all(line.as_bytes()).await?;
	writer.write_all(b"\n").await?;
	writer.flush().await?;
	Ok(())
}
