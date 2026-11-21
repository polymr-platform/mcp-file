use anyhow::{anyhow, bail, ensure, Result};
use cap_fs_ext::{DirExt, MetadataExt};
use cap_std::{
	ambient_authority,
	fs::{Dir, DirBuilder, OpenOptions},
};
use percent_encoding::percent_decode_str;
use reqwest::{
	dns::{Addrs, Name, Resolve, Resolving},
	header::{HeaderMap, HeaderName, HeaderValue, CONTENT_TYPE, LOCATION},
	redirect::Policy,
	Client, Response,
};
use serde_json::{json, Value};
use std::{
	io::{self, Write},
	net::{IpAddr, SocketAddr},
	path::{Component, Path, PathBuf},
	sync::Arc,
	time::Duration,
};
use tokio::time::Instant;
	use url::{Host, Url};

pub const DEFAULT_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
pub const DEFAULT_MAX_REDIRECTS: u64 = 5;
	pub const MAX_TIMEOUT_SECONDS: u64 = u32::MAX as u64;
	const STAGE_PREFIX: &str = ".mcp-download-";
	
	#[derive(Clone, Copy, Debug)]
	pub struct Limits {
	pub max_bytes: u64,
	pub timeout_seconds: u64,
	pub max_redirects: u64,
	}
	
	impl Default for Limits {
	fn default() -> Self {
		Self {
			max_bytes: DEFAULT_MAX_BYTES,
			timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
			max_redirects: DEFAULT_MAX_REDIRECTS,
		}
	}
	}

pub async fn file(
	args: &Value,
	destination: &Path,
	allow_local: bool,
	limits: Limits,
	check_path: impl Fn(&Path) -> Result<()>,
	) -> Result<Value> {
	let url = args
		.get("url")
		.and_then(Value::as_str)
		.ok_or_else(|| anyhow!("url is required"))?;
	let url = parse_url(url, None)?;
	let headers = parse_headers(args.get("headers"), url.scheme() == "https")?;
	let directory = open_directory(destination)?;
	verify_directory(destination, &directory)?;
	let filename = args
		.get("filename")
		.map(|value| {
			value
				.as_str()
				.filter(|name| safe_filename(name))
				.ok_or_else(|| anyhow!("filename must be a safe single filename"))
		})
		.transpose()?;
	if let Some(filename) = filename {
		check_path(&destination.join(filename))?;
	}
	let deadline = Instant::now()
		.checked_add(Duration::from_secs(limits.timeout_seconds))
		.ok_or_else(|| anyhow!("download_timeout_seconds exceeds platform timer range"))?;
	let mut timeout = Box::pin(tokio::time::sleep_until(deadline));
	let (url, mut response) = tokio::select! {
		biased;
		_ = &mut timeout => bail!("download timed out"),
		response = fetch(url, headers, limits.max_redirects, |url, headers| request(url, headers, allow_local)) => response?,
	};
	ensure!(
		response
			.content_length()
			.is_none_or(|length| length <= limits.max_bytes),
		"download exceeds byte limit"
	);
	let content_type = response
		.headers()
		.get(CONTENT_TYPE)
		.and_then(|header| {
			header
				.to_str()
				.map_err(|_| tracing::warn!("download response Content-Type is not text"))
				.ok()
		})
		.map(str::to_owned);
	let inferred;
	let filename = match filename {
		Some(name) => name,
		None => {
			inferred = match percent_decode_str(url.path().rsplit('/').next().unwrap_or(""))
				.decode_utf8()
			{
				Ok(name) => name,
				Err(_) => {
					tracing::warn!("download URL basename is not valid UTF-8");
					"".into()
				}
			};
			if safe_filename(&inferred) {
				&inferred
			}
			else {
				"unnamed"
			}
		}
	};
	check_path(&destination.join(filename))?;
	verify_directory(destination, &directory)?;
	let stage = Stage::create(&directory)?;
	let mut options = OpenOptions::new();
	options.write(true).create_new(true);
	#[cfg(unix)]
	{
		use cap_std::fs::OpenOptionsExt;
		options.mode(0o600);
	}
	let mut file = stage.dir().open_with("body", &options)?;
	let mut bytes_written = 0u64;
	loop {
		let chunk = tokio::select! {
			biased;
			_ = &mut timeout => bail!("download timed out"),
			chunk = response.chunk() => chunk.map_err(|_| anyhow!("failed to read download body"))?,
		};
		let Some(chunk) = chunk
		else {
			break;
		};
		bytes_written = bytes_written
			.checked_add(chunk.len() as u64)
			.filter(|&bytes| bytes <= limits.max_bytes)
			.ok_or_else(|| anyhow!("download exceeds byte limit"))?;
		file.write_all(&chunk)?;
	}
	drop(file);
	let filename_path = Path::new(filename);
	for number in 0..=1000 {
		let candidate = if number == 0 {
			filename.to_owned()
		}
		else if let Some(extension) = filename_path.extension().and_then(|ext| ext.to_str()) {
			let stem = filename_path
				.file_stem()
				.and_then(|stem| stem.to_str())
				.unwrap_or(filename);
			format!("{stem} ({number}).{extension}")
		}
		else {
			format!("{filename} ({number})")
		};
		let path = destination.join(&candidate);
		check_path(&path)?;
		verify_directory(destination, &directory)?;
		ensure!(Instant::now() < deadline, "download timed out");
		// Linking creates the destination atomically and cannot replace any existing entry.
		match stage.dir().hard_link("body", &directory, &candidate) {
			Ok(()) => {
				let mut result =
					json!({ "path": path, "filename": candidate, "bytes_written": bytes_written });
				if let Some(content_type) = content_type {
					result["content_type"] = json!(content_type);
				}
				return Ok(result);
			}
			Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
				tracing::debug!("download filename collision")
			}
			Err(err) => return Err(err.into()),
		}
	}
	bail!("too many download filename collisions")
}

fn parse_url(input: &str, base: Option<&Url>) -> Result<Url> {
	ensure!(
		input.len() <= 8192
			&& !input.is_empty()
			&& !input.contains('\\')
			&& !input.chars().any(char::is_control)
			&& input == input.trim(),
		"invalid download URL"
	);
	let explicit_scheme = input
		.split(['/', '?', '#'])
		.next()
		.is_some_and(|part| part.contains(':'));
	let mut url = if let Some(base) = base.filter(|_| !explicit_scheme) {
		if let Some(rest) = input.strip_prefix("//") {
			ensure!(valid_authority(rest), "invalid download URL authority");
		}
		base.join(input)
	}
	else {
		let (scheme, rest) = input
			.split_once("://")
			.ok_or_else(|| anyhow!("an absolute HTTP(S) URL is required"))?;
		ensure!(
			scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"),
			"an absolute HTTP(S) URL is required"
		);
		ensure!(valid_authority(rest), "invalid download URL authority");
		Url::parse(input)
	}
	.map_err(|_| anyhow!("invalid download URL"))?;
	ensure!(
		matches!(url.scheme(), "http" | "https") && url.has_host() && url.port() != Some(0),
		"an absolute HTTP(S) URL is required"
	);
	ensure!(
		url.username().is_empty() && url.password().is_none(),
		"download URL credentials are prohibited"
	);
	if let Some(base) = base {
		ensure!(
			base.scheme() != "https" || url.scheme() == "https",
			"HTTPS downgrade redirect denied"
		);
	}
	url.set_fragment(None);
	ensure!(url.as_str().len() <= 8192, "download URL is too long");
	Ok(url)
}

fn valid_authority(rest: &str) -> bool {
	let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
	!authority.is_empty() && !authority.contains('@')
}

fn parse_headers(input: Option<&Value>, https: bool) -> Result<HeaderMap> {
	let mut headers = HeaderMap::new();
	let Some(input) = input
	else {
		return Ok(headers);
	};
	let fields = input
		.as_object()
		.ok_or_else(|| anyhow!("headers must be an object of string values"))?;
	ensure!(fields.len() <= 32, "too many download headers");
	let mut size = 0;
	for (name, value) in fields {
		let value = value
			.as_str()
			.ok_or_else(|| anyhow!("header values must be strings"))?;
		size += name.len() + value.len();
		ensure!(size <= 16384, "download headers exceed size limit");
		let name = HeaderName::try_from(name.as_str())
			.map_err(|_| anyhow!("invalid download header name"))?;
		let name_str = name.as_str();
		let ordinary = matches!(
			name_str,
			"accept"
				| "accept-language"
				| "accept-encoding"
				| "cache-control"
				| "pragma" | "user-agent"
		);
		let credential = matches!(name_str, "authorization" | "cookie")
			|| name_str.split('-').any(|part| {
				matches!(
					part,
					"token"
						| "auth" | "authorization"
						| "cookie" | "key" | "secret"
						| "password" | "credential"
						| "credentials"
				)
			});
		let custom = name_str.starts_with("x-")
			&& ![
				"x-forwarded",
				"x-original",
				"x-rewrite",
				"x-real-ip",
				"x-http-method",
				"x-host",
				"x-scheme",
			]
			.iter()
			.any(|prefix| name_str.starts_with(prefix));
		ensure!(
			ordinary || matches!(name_str, "authorization" | "cookie") || custom,
			"download header is not permitted"
		);
		ensure!(https || !credential, "credential headers require HTTPS");
		ensure!(!headers.contains_key(&name), "duplicate download header");
		let mut value =
			HeaderValue::from_str(value).map_err(|_| anyhow!("invalid download header value"))?;
		value.set_sensitive(true);
		headers.insert(name, value);
	}
	Ok(headers)
}

async fn fetch(
	mut url: Url,
	mut headers: HeaderMap,
	mut redirects_left: u64,
	mut send: impl AsyncFnMut(Url, HeaderMap) -> Result<Response>,
) -> Result<(Url, Response)> {
	loop {
		let response = send(url.clone(), headers.clone()).await?;
		let status = response.status();
		if matches!(status.as_u16(), 301 | 302 | 303 | 307 | 308) {
			ensure!(redirects_left > 0, "too many download redirects");
			redirects_left -= 1;
			let next = redirect_url(&url, &response)?;
			if next.origin() != url.origin() {
				headers.clear();
			}
			url = next;
		}
		else {
			ensure!(
				status.is_success() && status.as_u16() != 206,
				"download failed with HTTP status {}",
				status.as_u16()
			);
			return Ok((url, response));
		}
	}
}

fn redirect_url(base: &Url, response: &Response) -> Result<Url> {
	let mut locations = response.headers().get_all(LOCATION).iter();
	let location = locations
		.next()
		.and_then(|header| {
			header
				.to_str()
				.map_err(|_| tracing::warn!("download redirect Location is not text"))
				.ok()
		})
		.ok_or_else(|| anyhow!("download redirect missing a valid Location"))?;
	ensure!(
		locations.next().is_none(),
		"download redirect has multiple Location headers"
	);
	parse_url(location, Some(base))
}

#[derive(Debug)]
struct PinnedDns {
	name: String,
	addresses: Vec<SocketAddr>,
}

impl Resolve for PinnedDns {
	fn resolve(&self, name: Name) -> Resolving {
		let addresses = (name.as_str() == self.name).then(|| self.addresses.clone());
		Box::pin(async move {
			let addresses =
				addresses.ok_or_else(|| io::Error::other("unexpected download DNS lookup"))?;
			Ok(Box::new(addresses.into_iter()) as Addrs)
		})
	}
}

async fn request(url: Url, headers: HeaderMap, allow_local: bool) -> Result<Response> {
	let port = url
		.port_or_known_default()
		.ok_or_else(|| anyhow!("invalid download port"))?;
	let host = url
		.host()
		.ok_or_else(|| anyhow!("download URL host is required"))?;
	let (name, addresses) = match host {
		Host::Domain(name) => {
			let addresses: Vec<_> = tokio::net::lookup_host((name, port))
				.await
				.map_err(|_| anyhow!("download DNS lookup failed"))?
				.take(65)
				.collect();
			ensure!(
				!addresses.is_empty() && addresses.len() <= 64,
				"invalid number of download DNS answers"
			);
			(name.to_owned(), addresses)
		}
		Host::Ipv4(ip) => (String::new(), vec![SocketAddr::new(ip.into(), port)]),
		Host::Ipv6(ip) => (String::new(), vec![SocketAddr::new(ip.into(), port)]),
	};
	ensure!(
		allow_local || addresses.iter().all(|addr| public_ip(addr.ip())),
		"download destination is not public"
	);
	let dns = PinnedDns { name, addresses };
	// Fail closed if the connector asks for any name other than the vetted one.
	let client = Client::builder()
		.dns_resolver(Arc::new(dns))
		.no_proxy()
		.redirect(Policy::none())
		.referer(false)
		.retry(reqwest::retry::never())
		.http1_only()
		.connect_timeout(Duration::from_secs(5))
		.read_timeout(Duration::from_secs(10))
		.no_gzip()
		.no_brotli()
		.no_deflate()
		.no_zstd()
		.build()
		.map_err(|_| anyhow!("could not initialize download HTTP client"))?;
	client
		.get(url)
		.headers(headers)
		.send()
		.await
		.map_err(|_| anyhow!("download HTTP request failed"))
}

fn public_ip(ip: IpAddr) -> bool {
	match ip {
		IpAddr::V4(ip) => !matches!(
			ip.octets(),
			[0 | 10 | 127 | 224..=255, ..]
				| [100, 64..=127, ..]
				| [169, 254, ..]
				| [172, 16..=31, ..]
				| [192, 0, 0 | 2, _]
				| [192, 88, 99, _]
				| [192, 168, ..]
				| [192, 175, 48, _]
				| [198, 18 | 19, ..]
				| [198, 51, 100, _]
				| [203, 0, 113, _]
		),
		IpAddr::V6(ip) => {
			if let Some(mapped) = ip.to_ipv4_mapped() {
				return public_ip(mapped.into());
			}
			let segments = ip.segments();
			// Global unicast only, excluding special-use, transition, and documentation prefixes.
			matches!(segments[0], 0x2000..=0x3fff)
				&& !matches!(
					segments,
					[0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0xfff, ..]
				)
		}
	}
}

fn safe_filename(name: &str) -> bool {
	if name.is_empty()
		|| name.len() > 240
		|| name.trim() != name
		|| name.ends_with('.')
		|| name.contains(['/', '\\', ':', '<', '>', '"', '|', '?', '*'])
		|| name.chars().any(char::is_control)
		|| name.to_ascii_lowercase().starts_with(STAGE_PREFIX)
	{
		return false;
	}
	let stem = name
		.split('.')
		.next()
		.unwrap_or("")
		.trim_end()
		.to_ascii_uppercase();
	!matches!(
		stem.as_str(),
		"CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
	) && !["COM", "LPT"].iter().any(|prefix| {
		stem.strip_prefix(prefix).is_some_and(|n| {
			(n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
				|| matches!(n, "\u{b9}" | "\u{b2}" | "\u{b3}")
		})
	})
}

fn open_directory(path: &Path) -> Result<Dir> {
	let mut base = PathBuf::new();
	let mut components = path.components().peekable();
	while let Some(Component::Prefix(_) | Component::RootDir) = components.peek() {
		base.push(components.next().unwrap().as_os_str());
	}
	ensure!(base.is_absolute(), "download directory must be absolute");
	let mut directory = Dir::open_ambient_dir(base, ambient_authority())?;
	for part in components {
		let Component::Normal(part) = part
		else {
			bail!("invalid download directory component");
		};
		directory = directory.open_dir_nofollow(part)?;
	}
	Ok(directory)
}

fn verify_directory(path: &Path, directory: &Dir) -> Result<()> {
	ensure!(
		path.canonicalize()? == path,
		"download directory is not canonical"
	);
	let current = open_directory(path)?.dir_metadata()?;
	let opened = directory.dir_metadata()?;
	ensure!(
		(current.dev(), current.ino()) == (opened.dev(), opened.ino()),
		"download directory changed"
	);
	Ok(())
}

struct Stage(Option<Dir>);

impl Stage {
	fn create(parent: &Dir) -> Result<Self> {
		let name = format!("{STAGE_PREFIX}{}", uuid::Uuid::new_v4());
		let builder = DirBuilder::new();
		#[cfg(unix)]
		let builder = {
			use cap_std::fs::DirBuilderExt;
			let mut builder = builder;
			builder.mode(0o700);
			builder
		};
		parent.create_dir_with(&name, &builder)?;
		match parent.open_dir_nofollow(&name) {
			Ok(dir) => Ok(Self(Some(dir))),
			Err(err) => {
				if let Err(cleanup) = parent.remove_dir(&name) {
					tracing::warn!(kind = ?cleanup.kind(), "could not clean up download staging directory");
				}
				Err(err.into())
			}
		}
	}

	fn dir(&self) -> &Dir {
		self.0.as_ref().unwrap()
	}
}

impl Drop for Stage {
	fn drop(&mut self) {
		let dir = self.0.take().unwrap();
		if let Err(err) = dir.remove_file("body") {
			tracing::debug!(kind = ?err.kind(), "could not remove staged download body");
		}
		if let Err(err) = dir.remove_open_dir() {
			tracing::warn!(kind = ?err.kind(), "could not clean up download staging directory");
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn public_address_classification() {
		for denied in [
			"0.0.0.0",
			"10.0.0.1",
			"100.64.0.1",
			"127.1.2.3",
			"169.254.169.254",
			"172.31.0.1",
			"192.0.0.8",
			"192.168.0.1",
			"198.18.0.1",
			"203.0.113.1",
			"224.0.0.1",
			"255.255.255.255",
			"::",
			"::1",
			"::127.0.0.1",
			"::ffff:127.0.0.1",
			"::ffff:10.1.2.3",
			"64:ff9b::7f00:1",
			"2001:db8::1",
			"2002:7f00:1::",
			"3fff::1",
			"fc00::1",
			"fe80::1",
			"ff02::1",
		] {
			assert!(!public_ip(denied.parse().unwrap()), "{denied}");
		}
		for allowed in [
			"1.1.1.1",
			"8.8.8.8",
			"::ffff:8.8.8.8",
			"2606:4700:4700::1111",
		] {
			assert!(public_ip(allowed.parse().unwrap()), "{allowed}");
		}
	}

	#[test]
	fn credential_headers_and_url_downgrades() {
		let headers =
			json!({"Authorization":"Bearer test", "Cookie":"test=credential", "X-Api-Key":"test"});
		assert!(parse_headers(Some(&headers), false).is_err());
		let parsed = parse_headers(Some(&headers), true).unwrap();
		assert!(parsed.values().all(HeaderValue::is_sensitive));
		let base = Url::parse("https://example.invalid/file").unwrap();
		for url in [
			"http://example.invalid/file",
			"https://@example.invalid/file",
			"//user:password@example.invalid/",
			"///example.invalid/",
			"https:bad",
		] {
			assert!(parse_url(url, Some(&base)).is_err(), "{url}");
		}
	}

	#[tokio::test]
	async fn denied_redirect_does_not_dial_local_target() {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};
		let origin = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let denied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let origin_addr = origin.local_addr().unwrap();
		let denied_addr = denied.local_addr().unwrap();
		let server = tokio::spawn(async move {
			let (mut stream, _) = origin.accept().await.unwrap();
			let mut request = Vec::new();
			while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
				request.push(stream.read_u8().await.unwrap());
			}
			stream.write_all(format!("HTTP/1.1 302 Found\r\nLocation: http://{denied_addr}/private\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
		});
		let url = Url::parse("http://example.invalid/start").unwrap();
		// Only the first (synthetic public) hop uses a loopback fixture transport.
		let result = fetch(url, HeaderMap::new(), DEFAULT_MAX_REDIRECTS, async |url, headers| {
			if url.host_str() == Some("example.invalid") {
				request(
					Url::parse(&format!("http://{origin_addr}/start")).unwrap(),
					headers,
					true,
				)
				.await
			}
			else {
				request(url, headers, false).await
			}
		})
		.await;
		server.await.unwrap();
		assert_eq!(
			result.unwrap_err().to_string(),
			"download destination is not public"
		);
		assert!(
			tokio::time::timeout(Duration::from_millis(50), denied.accept())
				.await
				.is_err()
		);
	}
}
