// This file is part of Substrate.

// Copyright (C) Parity Technologies (UK) Ltd.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.
//! HTTPS client for the queries of the markets.

use crate::{metrics::Metrics, LOG_TARGET};
use bytes::Bytes;
use futures::{channel::mpsc, future::try_join_all, stream::FuturesUnordered, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::{body::Incoming, Response, Uri};
use hyper_rustls::HttpsConnector;
use hyper_util::{
	client::legacy::{connect::HttpConnector, Client},
	rt::TokioExecutor,
};
use parking_lot::Mutex;
use sp_price_oracle::market::{Market, MarketId, Method, QueryTag, Request};
use std::{
	collections::{BTreeMap, BTreeSet},
	future::Future,
	pin::Pin,
	sync::Arc,
	task::{Context, Poll},
	time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;
use tower_service::Service;

/// Name of the query parameter added to a request to skip the cache.
pub const SKIP_CACHE_PARAM: &str = "_";
/// How long a market is not queried after a venue answered to one of its requests with a client
/// error (`4xx`). The pause doubles with every further client error, up to
/// [`MAX_CLIENT_ERROR_PAUSE`], until the market is not successfully queried again.
pub const CLIENT_ERROR_PAUSE: Duration = Duration::from_secs(60);
/// The longest pause of a market whose requests keep failing with a client error.
pub const MAX_CLIENT_ERROR_PAUSE: Duration = Duration::from_secs(60 * 60);
/// Upper bound on the combined length of the host and the path of a request, in bytes.
pub const MAX_HOST_AND_PATH: usize = 2 * 1024;
/// Upper bound on `max_response_bytes` of a request, whatever is configured on chain. The runtime
/// decodes a body inside the tick, one market after another, into JSON values that take several
/// times the memory of the text, so the size of a response bounds the time and the memory it can
/// cost a tick.
pub const MAX_RESPONSE_BYTES: u32 = 1024 * 1024;
/// Upper bound on `timeout_ms` of a request.
pub const MAX_TIMEOUT_MS: u32 = 12_000;
/// Time an idle connection is kept for reuse before it is closed.
const POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Error of a request performed by the [`Fetcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
	/// The request cannot be turned into a valid HTTP request. The reason names the offending
	/// part: host, path, a query parameter or a header.
	InvalidRequest(&'static str),
	/// The connection, the TLS handshake or the transfer failed.
	Transport(String),
	/// The server answered with a status code outside `2xx`.
	Status(u16),
	/// The response body exceeds `max_response_bytes` of the request.
	TooLarge,
	/// The request did not complete within `timeout_ms` of the request.
	Timeout,
}

impl std::fmt::Display for FetchError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::InvalidRequest(reason) => write!(f, "invalid request: {reason}"),
			Self::Transport(reason) => write!(f, "transport error: {reason}"),
			Self::Status(status) => write!(f, "status {status}"),
			Self::TooLarge => write!(f, "response too large"),
			Self::Timeout => write!(f, "timed out"),
		}
	}
}

impl FetchError {
	/// The result label of the market results metric.
	pub(crate) fn label(&self) -> &'static str {
		match self {
			Self::InvalidRequest(_) => "invalid_request",
			Self::Transport(_) => "transport",
			Self::Status(_) => "status",
			Self::TooLarge => "too_large",
			Self::Timeout => "timeout",
		}
	}
}

/// HTTPS client for the queries of the markets.
///
/// One instance serves all requests of the service. Connections are kept alive between
/// requests and reused, HTTP/1.1 and HTTP/2 are supported, and server certificates are verified
/// against the operating system's root store. Redirects are not followed.
///
/// Every request is subject to the caps [`MAX_HOST_AND_PATH`], [`MAX_RESPONSE_BYTES`] and
/// [`MAX_TIMEOUT_MS`] in addition to its own limits.
///
/// Requires the root certificates of the operating system. `SSL_CERT_FILE` and `SSL_CERT_DIR`
/// override their location. Returns an error if no root certificate can be loaded; no bundled
/// set is used instead.
#[derive(Clone)]
pub struct Fetcher {
	client: Client<MeteredConnector<HttpsConnector<HttpConnector>>, Full<Bytes>>,
	scheme: &'static str,
	/// The markets that failed with a client error and were not successfully queried since.
	paused: Arc<Mutex<BTreeMap<MarketId, Pause>>>,
}

/// The pause of a market that failed with a client error.
struct Pause {
	/// The time when the market can be queried again.
	until: Instant,
	/// How long the market is paused if it fails with a client error again.
	next: Duration,
}

impl Pause {
	/// The pause after a first client error at `now`.
	fn new(now: Instant) -> Self {
		let mut pause = Self { until: now, next: CLIENT_ERROR_PAUSE };
		pause.extend(now);
		pause
	}

	/// Pause again after one more client error at `now`, for twice as long as the last time.
	fn extend(&mut self, now: Instant) {
		self.until = now + self.next;
		self.next = (self.next * 2).min(MAX_CLIENT_ERROR_PAUSE);
	}

	/// Returns `true` if the pause has ended at `now`.
	fn is_over(&self, now: Instant) -> bool {
		self.until <= now
	}
}

/// The pauses of the markets that failed with a client error.
impl Fetcher {
	/// Returns `true` if market `id` is paused and should not be queried at the moment.
	fn is_market_paused(&self, id: MarketId) -> bool {
		self.paused.lock().get(&id).is_some_and(|pause| !pause.is_over(Instant::now()))
	}

	/// Pause market `id` after a client error, for twice as long as after its last one.
	fn pause_market(&self, id: MarketId) {
		let now = Instant::now();
		let mut paused = self.paused.lock();
		let pause = paused
			.entry(id)
			.and_modify(|pause| pause.extend(now))
			.or_insert_with(|| Pause::new(now));
		log::debug!(
			target: LOG_TARGET,
			"Market {id:?} paused for {:?} after a client error",
			pause.until - now,
		);
	}

	/// Clear the pause of market `id`.
	fn clear_market_pause(&self, id: MarketId) {
		self.paused.lock().remove(&id);
	}

	/// Clear the pauses of the markets that are not among `markets`.
	fn retain_market_pauses(&self, markets: &[Market]) {
		self.paused.lock().retain(|id, _| markets.iter().any(|market| market.id == *id));
	}
}

/// A decorator for a hyper connector to record metrics for every connection it opens.
#[derive(Clone)]
struct MeteredConnector<C> {
	inner: C,
	metrics: Metrics,
}

impl<C> Service<Uri> for MeteredConnector<C>
where
	C: Service<Uri>,
	C::Future: Send + 'static,
{
	type Response = C::Response;
	type Error = C::Error;
	type Future = Pin<Box<dyn Future<Output = Result<C::Response, C::Error>> + Send>>;

	fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
		self.inner.poll_ready(cx)
	}

	fn call(&mut self, uri: Uri) -> Self::Future {
		let mut attempt = ConnectionAttempt {
			host: uri.host().unwrap_or_default().to_owned(),
			metrics: self.metrics.clone(),
			started: Instant::now(),
			result: "cancelled",
		};
		let connecting = self.inner.call(uri);
		Box::pin(async move {
			let result = connecting.await;
			attempt.finish(result.is_ok());
			result
		})
	}
}

/// An attempt to open a connection, recorded when dropped. It stays `cancelled` when the request
/// ends before the connection is open or failed, e.g. on a timeout.
struct ConnectionAttempt {
	host: String,
	metrics: Metrics,
	started: Instant,
	result: &'static str,
}

impl ConnectionAttempt {
	/// The connection was `opened`, or failed to.
	fn finish(&mut self, opened: bool) {
		self.result = if opened { "ok" } else { "error" };
	}
}

impl Drop for ConnectionAttempt {
	fn drop(&mut self) {
		let elapsed = self.started.elapsed();
		log::debug!(
			target: LOG_TARGET,
			"New connection to {}: {} after {elapsed:?}",
			self.host,
			self.result,
		);
		self.metrics.on_connection(&self.host, self.result, elapsed);
	}
}

/// The responses to the queries of one market, one per query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketResponses {
	/// The market.
	pub market: MarketId,
	/// The response body of every query of the market, by query tag.
	pub responses: Vec<(QueryTag, Vec<u8>)>,
}

/// Reason a market has no responses in a tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarketFailure {
	/// A query of the market failed.
	Query {
		/// The tag of the query.
		tag: QueryTag,
		/// The host and the path it went to.
		url: String,
		/// How long after it was sent.
		after: Duration,
		/// Why.
		error: FetchError,
	},
	/// Not every query of the market answered before the tick deadline.
	Deadline,
	/// The market was not queried: one of its requests failed with a client error and the queries
	/// to the market were paused. The pause is not over yet.
	Paused,
}

impl std::fmt::Display for MarketFailure {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Query { tag, url, after, error } => {
				write!(f, "query {} to {url}: {error} after {after:?}", tag.0)
			},
			Self::Deadline => write!(f, "tick deadline reached"),
			Self::Paused => write!(f, "paused after a client error"),
		}
	}
}

impl MarketFailure {
	/// The result label of the market results metric.
	pub(crate) fn label(&self) -> &'static str {
		match self {
			Self::Query { error, .. } => error.label(),
			Self::Deadline => "deadline",
			Self::Paused => "paused",
		}
	}

	/// The failure is a client error.
	fn is_client_error(&self) -> bool {
		matches!(self, Self::Query { error: FetchError::Status(400..=499), .. })
	}
}

impl Fetcher {
	/// Create the client.
	pub fn new(metrics: Metrics) -> std::io::Result<Self> {
		let connector = hyper_rustls::HttpsConnectorBuilder::new()
			.with_provider_and_native_roots(rustls::crypto::ring::default_provider())?
			.https_or_http()
			.enable_http1()
			.enable_http2()
			.build();
		let client = Client::builder(TokioExecutor::new())
			.pool_idle_timeout(POOL_IDLE_TIMEOUT)
			.build(MeteredConnector { inner: connector, metrics });
		Ok(Self { client, scheme: "https", paused: Default::default() })
	}

	/// A client that speaks plain HTTP, for tests against loopback servers.
	#[cfg(test)]
	fn plain_http() -> Self {
		Self { scheme: "http", ..Self::new(Metrics::default()).unwrap() }
	}

	/// The URL of `request`: `https://{host}{path}?{query}`, with the query names and values
	/// percent encoded. The scheme is always `https`.
	///
	/// A request with `skip_cache` set to true gets the parameter [`SKIP_CACHE_PARAM`] with the
	/// time in nanoseconds.
	pub fn url(request: &Request) -> Result<Uri, FetchError> {
		Self::url_with_scheme("https", request)
	}

	fn url_with_scheme(scheme: &str, request: &Request) -> Result<Uri, FetchError> {
		let invalid = FetchError::InvalidRequest;
		if request.host.len() + request.path.len() > MAX_HOST_AND_PATH {
			return Err(invalid("host and path too long"));
		}
		let host = std::str::from_utf8(&request.host).map_err(|_| invalid("host is not UTF-8"))?;
		let path = std::str::from_utf8(&request.path).map_err(|_| invalid("path is not UTF-8"))?;
		if !is_host(host) {
			return Err(invalid("malformed host"));
		}
		if !path.starts_with('/') || path.contains(['?', '#']) {
			return Err(invalid("malformed path"));
		}

		let mut url = url::Url::parse(&format!("{scheme}://{host}{path}"))
			.map_err(|_| invalid("malformed host or path"))?;
		if !request.query.is_empty() || request.skip_cache {
			let mut pairs = url.query_pairs_mut();
			for (name, value) in &request.query {
				let name =
					std::str::from_utf8(name).map_err(|_| invalid("query name is not UTF-8"))?;
				let value =
					std::str::from_utf8(value).map_err(|_| invalid("query value is not UTF-8"))?;
				pairs.append_pair(name, value);
			}
			if request.skip_cache {
				let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
				pairs.append_pair(SKIP_CACHE_PARAM, &now.as_nanos().to_string());
			}
		}
		url.as_str().parse().map_err(|_| invalid("malformed URL"))
	}

	/// Fetch every query of every market in `markets` concurrently, until `deadline`.
	///
	/// A market is complete once all its queries answered successfully. Complete markets are
	/// sent to `sink` as they complete. Returns the markets without responses, each with its
	/// reason, once every market completed or failed, or at `deadline`, whichever comes first.
	/// Requests still in flight at the deadline are abandoned.
	///
	/// A market that failed with a client error (`4xx`) is not queried for the next
	/// [`CLIENT_ERROR_PAUSE`] and fails with [`MarketFailure::Paused`] variant. Every further
	/// client error doubles the pause, up to [`MAX_CLIENT_ERROR_PAUSE`].
	pub async fn fetch_markets(
		&self,
		markets: &[Market],
		deadline: Instant,
		sink: mpsc::UnboundedSender<MarketResponses>,
	) -> Vec<(MarketId, MarketFailure)> {
		self.retain_market_pauses(markets);
		let mut pending: BTreeSet<MarketId> = markets.iter().map(|m| m.id).collect();
		let mut failures = Vec::new();
		let mut tasks: FuturesUnordered<_> =
			markets.iter().map(|market| self.fetch_market(market)).collect();

		let run = async {
			while let Some((id, result)) = tasks.next().await {
				pending.remove(&id);
				match result {
					Ok(responses) => {
						self.clear_market_pause(id);
						let _ = sink.unbounded_send(responses);
					},
					Err(failure) => {
						if failure.is_client_error() {
							self.pause_market(id);
						}
						failures.push((id, failure))
					},
				}
			}
		};
		if tokio::time::timeout_at(deadline, run).await.is_err() {
			failures.extend(pending.into_iter().map(|id| (id, MarketFailure::Deadline)));
		}
		failures
	}

	/// Fetch every query of the `market`. Fails with the one of its queries fails, or querying the
	/// market is paused.
	async fn fetch_market(
		&self,
		market: &Market,
	) -> (MarketId, Result<MarketResponses, MarketFailure>) {
		if self.is_market_paused(market.id) {
			return (market.id, Err(MarketFailure::Paused));
		}
		let queries = market.queries.iter().map(|query| async move {
			let sent = Instant::now();
			self.fetch(&query.request).await.map(|body| (query.tag, body)).map_err(|error| {
				MarketFailure::Query {
					tag: query.tag,
					url: query.request.host_and_path(),
					after: sent.elapsed(),
					error,
				}
			})
		});
		// The first failed query fails the market and cancels its other queries.
		let responses = try_join_all(queries)
			.await
			.map(|responses| MarketResponses { market: market.id, responses });
		(market.id, responses)
	}

	/// Perform `request` and return the response body.
	pub async fn fetch(&self, request: &Request) -> Result<Vec<u8>, FetchError> {
		let uri = Self::url_with_scheme(self.scheme, request)?;
		self.send(uri, request).await
	}

	/// Perform `request` against `uri` with the method, headers, body, timeout and response size
	/// limit of `request`.
	async fn send(&self, uri: Uri, request: &Request) -> Result<Vec<u8>, FetchError> {
		let invalid = FetchError::InvalidRequest;
		let method = match request.method {
			Method::Get => hyper::Method::GET,
			Method::Post => hyper::Method::POST,
		};
		let mut builder = hyper::Request::builder().method(method).uri(uri);
		for header in &request.headers {
			builder = builder.header(header.name.as_slice(), header.value.as_slice());
		}
		let http_request = builder
			.body(Full::new(Bytes::copy_from_slice(&request.body)))
			.map_err(|_| invalid("malformed header"))?;

		let timeout = Duration::from_millis(request.timeout_ms.min(MAX_TIMEOUT_MS).into());
		let max_bytes = request.max_response_bytes.min(MAX_RESPONSE_BYTES) as usize;

		let response = async {
			match self.send_request(http_request.clone(), max_bytes).await {
				// Retry once within the same timeout after a transport error. This handles the case
				// when an idle connection from pervious tick is closed by the server.
				Err(FetchError::Transport(_)) => self.send_request(http_request, max_bytes).await,
				result => result,
			}
		};
		tokio::time::timeout(timeout, response)
			.await
			.unwrap_or(Err(FetchError::Timeout))
	}

	/// Send `http_request` and read the response body, up to `max_bytes`.
	async fn send_request(
		&self,
		http_request: hyper::Request<Full<Bytes>>,
		max_bytes: usize,
	) -> Result<Vec<u8>, FetchError> {
		let response = self
			.client
			.request(http_request)
			.await
			.map_err(|e| FetchError::Transport(format!("{e:?}")))?;
		if !response.status().is_success() {
			return Err(FetchError::Status(response.status().as_u16()));
		}
		read_body(response, max_bytes).await
	}
}

/// Whether `host` is a host name of letters, digits, `.` and `-`, optionally followed by `:`
/// and a decimal port number.
fn is_host(host: &str) -> bool {
	let (name, port) = match host.split_once(':') {
		Some((name, port)) => (name, Some(port)),
		None => (host, None),
	};
	let name_ok = !name.is_empty() &&
		name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
	let port_ok = port.map_or(true, |p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
	name_ok && port_ok
}

/// Read the body of `response` in full. Fails with [`FetchError::TooLarge`] as soon as the
/// bytes read exceed `max_bytes`.
async fn read_body(response: Response<Incoming>, max_bytes: usize) -> Result<Vec<u8>, FetchError> {
	let mut body = response.into_body();
	let mut bytes = Vec::new();
	while let Some(frame) = body.frame().await {
		let frame = frame.map_err(|e| FetchError::Transport(format!("{e:?}")))?;
		if let Some(data) = frame.data_ref() {
			if bytes.len() + data.len() > max_bytes {
				return Err(FetchError::TooLarge);
			}
			bytes.extend_from_slice(data);
		}
	}
	Ok(bytes)
}

#[cfg(test)]
mod tests {
	use super::*;
	use sp_price_oracle::market::Header;

	fn request(host: &str, path: &str, query: &[(&str, &str)]) -> Request {
		Request {
			method: Method::Get,
			host: host.into(),
			path: path.into(),
			query: query
				.iter()
				.map(|(n, v)| (n.as_bytes().to_vec(), v.as_bytes().to_vec()))
				.collect(),
			headers: vec![],
			body: vec![],
			timeout_ms: 5_000,
			max_response_bytes: 64 * 1024,
			skip_cache: false,
		}
	}

	#[test]
	fn url_is_assembled_and_encoded() {
		let uri = Fetcher::url(&request(
			"api.binance.com",
			"/api/v3/depth",
			&[("symbol", "DOTUSDT"), ("limit", "100")],
		))
		.unwrap();
		assert_eq!(
			uri.to_string(),
			"https://api.binance.com/api/v3/depth?symbol=DOTUSDT&limit=100"
		);

		let uri =
			Fetcher::url(&request("api.kraken.com", "/0/public/Depth", &[("pair", "DOT/USD")]))
				.unwrap();
		assert_eq!(uri.to_string(), "https://api.kraken.com/0/public/Depth?pair=DOT%2FUSD");

		let uri = Fetcher::url(&request("x.io", "/p", &[("a b", "c&d=e"), ("f", "")])).unwrap();
		assert_eq!(uri.to_string(), "https://x.io/p?a+b=c%26d%3De&f=");

		let uri = Fetcher::url(&request("x.io", "/p", &[])).unwrap();
		assert_eq!(uri.to_string(), "https://x.io/p");
	}

	#[test]
	fn invalid_requests_are_rejected() {
		let invalid = |r: Request| matches!(Fetcher::url(&r), Err(FetchError::InvalidRequest(_)));
		assert!(invalid(request("", "/p", &[])));
		assert!(invalid(request("x.io/evil", "/p", &[])));
		assert!(invalid(request("user@x.io", "/p", &[])));
		assert!(invalid(request("x.io:", "/p", &[])));
		assert!(invalid(request("x.io:abc", "/p", &[])));
		assert!(invalid(request("x io", "/p", &[])));
		assert!(Fetcher::url(&request("x.io:8443", "/p", &[])).is_ok());
		assert!(invalid(request("x.io", "p", &[])));
		assert!(invalid(request("x.io", "/p?x=1", &[])));
		assert!(invalid(request("x.io", "/p#frag", &[])));
		assert!(invalid(request("x.io", &"/a".repeat(MAX_HOST_AND_PATH), &[])));
		let mut r = request("x.io", "/p", &[]);
		r.host = vec![0xff];
		assert!(invalid(r));
	}

	#[test]
	fn scheme_is_always_https() {
		let uri = Fetcher::url(&request("http:", "//x.io/p", &[]));
		assert!(matches!(uri, Err(FetchError::InvalidRequest(_))));
		let uri = Fetcher::url(&request("x.io", "/p", &[])).unwrap();
		assert_eq!(uri.scheme_str(), Some("https"));
	}

	/// A loopback HTTP server answering every request with `status` and `body`.
	async fn serve(status: u16, body: Vec<u8>) -> Uri {
		serve_after(status, body, Duration::ZERO).await
	}

	/// A loopback HTTP server answering every request with `status` and `body` after `delay`.
	async fn serve_after(status: u16, body: Vec<u8>, delay: Duration) -> Uri {
		use hyper::{server::conn::http1, service::service_fn};
		use hyper_util::rt::TokioIo;
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move {
			loop {
				let (stream, _) = listener.accept().await.unwrap();
				let body = body.clone();
				tokio::spawn(async move {
					let service = service_fn(move |_req| {
						let body = body.clone();
						async move {
							tokio::time::sleep(delay).await;
							Ok::<_, std::convert::Infallible>(
								Response::builder()
									.status(status)
									.body(Full::new(Bytes::from(body)))
									.unwrap(),
							)
						}
					});
					let _ =
						http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
				});
			}
		});
		format!("http://{addr}/").parse().unwrap()
	}

	#[tokio::test]
	async fn body_is_returned_within_limits() {
		let uri = serve(200, b"{\"price\":\"4.2\"}".to_vec()).await;
		let fetcher = Fetcher::new(Metrics::default()).unwrap();
		let mut r = request("x.io", "/p", &[]);
		r.headers.push(Header { name: b"user-agent".to_vec(), value: b"test".to_vec() });
		assert_eq!(fetcher.send(uri, &r).await.unwrap(), b"{\"price\":\"4.2\"}");
	}

	#[test]
	fn skipping_the_cache_adds_a_new_value_to_every_url() {
		let mut r = request("x.io", "/p", &[("symbol", "DOTUSDT")]);
		r.skip_cache = true;
		let value = |r: &Request| {
			let url = Fetcher::url(r).unwrap().to_string();
			let value = url.strip_prefix("https://x.io/p?symbol=DOTUSDT&_=").unwrap().to_owned();
			assert!(!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()));
			value
		};
		let first = value(&r);
		std::thread::sleep(Duration::from_millis(1));
		assert_ne!(first, value(&r));

		// The parameter is also added to a request without a query.
		r.query.clear();
		assert!(Fetcher::url(&r).unwrap().to_string().starts_with("https://x.io/p?_="));
	}

	#[tokio::test]
	async fn oversized_body_is_rejected() {
		let uri = serve(200, vec![b'x'; 1_000]).await;
		let fetcher = Fetcher::new(Metrics::default()).unwrap();
		let mut r = request("x.io", "/p", &[]);
		r.max_response_bytes = 999;
		assert_eq!(fetcher.send(uri.clone(), &r).await, Err(FetchError::TooLarge));
		r.max_response_bytes = 1_000;
		assert_eq!(fetcher.send(uri, &r).await.unwrap().len(), 1_000);
	}

	#[tokio::test]
	async fn non_success_status_is_an_error() {
		let uri = serve(429, b"slow down".to_vec()).await;
		let fetcher = Fetcher::new(Metrics::default()).unwrap();
		assert_eq!(
			fetcher.send(uri, &request("x.io", "/p", &[])).await,
			Err(FetchError::Status(429))
		);
	}

	#[tokio::test]
	async fn unreachable_host_is_a_transport_error() {
		let fetcher = Fetcher::new(Metrics::default()).unwrap();
		let uri: Uri = "http://127.0.0.1:1/".parse().unwrap();
		assert!(matches!(
			fetcher.send(uri, &request("x.io", "/p", &[])).await,
			Err(FetchError::Transport(_))
		));
	}

	#[tokio::test]
	async fn transport_error_is_retried_once() {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};
		// A server that closes the first `failing` connections after reading the request, and
		// answers on the ones after.
		async fn serve_failing(failing: usize) -> Uri {
			let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
			let uri = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
			tokio::spawn(async move {
				for connection in 0.. {
					let (mut stream, _) = listener.accept().await.unwrap();
					let _ = stream.read(&mut [0u8; 1024]).await;
					if connection >= failing {
						let answer = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok";
						let _ = stream.write_all(answer).await;
					}
				}
			});
			uri
		}
		let fetcher = Fetcher::new(Metrics::default()).unwrap();
		let r = request("x.io", "/p", &[]);
		assert_eq!(fetcher.send(serve_failing(1).await, &r).await.unwrap(), b"ok");
		assert!(matches!(
			fetcher.send(serve_failing(2).await, &r).await,
			Err(FetchError::Transport(_))
		));
	}

	use sp_price_oracle::{
		market::{Query, VenueId},
		PairId,
	};

	/// A market of `id` with one query per `(tag, server)`.
	fn market(id: u32, queries: &[(u8, &Uri)]) -> Market {
		let queries = queries
			.iter()
			.map(|(tag, uri)| {
				let authority = uri.authority().unwrap().as_str();
				Query { tag: QueryTag(*tag), request: request(authority, "/", &[]) }
			})
			.collect();
		Market { id: MarketId(id), venue: VenueId(id), pair: PairId(1), queries }
	}

	fn drain(rx: &mut mpsc::UnboundedReceiver<MarketResponses>) -> Vec<MarketResponses> {
		let mut out = Vec::new();
		while let Ok(r) = rx.try_recv() {
			out.push(r);
		}
		out
	}

	#[tokio::test]
	async fn complete_markets_are_sent_and_failures_returned() {
		let book = serve(200, b"book".to_vec()).await;
		let trades = serve(200, b"trades".to_vec()).await;
		let broken = serve(500, vec![]).await;
		let markets = vec![
			market(1, &[(0, &book), (1, &trades)]),
			market(2, &[(0, &book), (1, &broken)]),
			market(3, &[(0, &book)]),
		];
		let (tx, mut rx) = mpsc::unbounded();
		let failures = Fetcher::plain_http()
			.fetch_markets(&markets, Instant::now() + Duration::from_secs(5), tx)
			.await;

		let mut complete = drain(&mut rx);
		complete.sort_by_key(|r| r.market);
		assert_eq!(complete.len(), 2);
		assert_eq!(complete[0].market, MarketId(1));
		assert_eq!(
			complete[0].responses,
			vec![(QueryTag(0), b"book".to_vec()), (QueryTag(1), b"trades".to_vec())]
		);
		assert_eq!(complete[1].market, MarketId(3));
		assert_eq!(failures.len(), 1);
		assert_eq!(failures[0].0, MarketId(2));
		let MarketFailure::Query { tag, url, error, .. } = &failures[0].1 else {
			panic!("not a query")
		};
		assert_eq!((*tag, error), (QueryTag(1), &FetchError::Status(500)));
		assert!(url.starts_with("127.0.0.1:"), "{url}");
	}

	/// Fetch `markets` once and return how the first of them failed, if it did.
	async fn fetch_once(fetcher: &Fetcher, markets: &[Market]) -> Option<MarketFailure> {
		let (tx, _rx) = mpsc::unbounded();
		let deadline = Instant::now() + Duration::from_secs(5);
		fetcher
			.fetch_markets(markets, deadline, tx)
			.await
			.pop()
			.map(|(_, failure)| failure)
	}

	/// End the pause of market `id`, keeping how long its next pause is.
	fn end_pause(fetcher: &Fetcher, id: u32) {
		fetcher.paused.lock().get_mut(&MarketId(id)).unwrap().until = Instant::now();
	}

	/// How long market `id` is still paused, and how long its next pause is.
	fn pause_of(fetcher: &Fetcher, id: u32) -> Option<(Duration, Duration)> {
		let paused = fetcher.paused.lock();
		paused.get(&MarketId(id)).map(|p| (p.until - Instant::now(), p.next))
	}

	#[tokio::test]
	async fn market_is_paused_after_a_client_error() {
		let client_error = serve(451, vec![]).await;
		let markets = vec![market(1, &[(0, &client_error)])];
		let fetcher = Fetcher::plain_http();
		let failed = |failure| {
			matches!(failure, Some(MarketFailure::Query { error: FetchError::Status(451), .. }))
		};

		// The client error pauses the market, so the next fetch does not query it.
		assert!(failed(fetch_once(&fetcher, &markets).await));
		assert_eq!(fetch_once(&fetcher, &markets).await, Some(MarketFailure::Paused));

		// Once the pause is over the market is queried again.
		end_pause(&fetcher, 1);
		assert!(failed(fetch_once(&fetcher, &markets).await));
		assert_eq!(fetch_once(&fetcher, &markets).await, Some(MarketFailure::Paused));
	}

	#[tokio::test]
	async fn pause_doubles_with_every_client_error_up_to_the_maximum() {
		let client_error = serve(451, vec![]).await;
		let markets = vec![market(1, &[(0, &client_error)])];
		let fetcher = Fetcher::plain_http();

		let mut expected = CLIENT_ERROR_PAUSE;
		// One client error more than it takes to reach the maximum.
		for _ in 0..8 {
			fetch_once(&fetcher, &markets).await;
			let (left, next) = pause_of(&fetcher, 1).unwrap();
			assert!(left <= expected && left > expected - Duration::from_secs(5), "{left:?}");
			expected = (expected * 2).min(MAX_CLIENT_ERROR_PAUSE);
			assert_eq!(next, expected);
			end_pause(&fetcher, 1);
		}
		assert_eq!(expected, MAX_CLIENT_ERROR_PAUSE);
	}

	#[tokio::test]
	async fn pause_starts_over_once_the_market_is_fetched() {
		let client_error = serve(451, vec![]).await;
		let broken = serve(500, vec![]).await;
		let healthy = serve(200, vec![]).await;
		let fetcher = Fetcher::plain_http();

		// Two client errors: the next pause is four times the first one.
		for _ in 0..2 {
			fetch_once(&fetcher, &[market(1, &[(0, &client_error)])]).await;
			end_pause(&fetcher, 1);
		}
		assert_eq!(pause_of(&fetcher, 1).unwrap().1, CLIENT_ERROR_PAUSE * 4);

		// A failure that is not a client error changes nothing.
		assert!(fetch_once(&fetcher, &[market(1, &[(0, &broken)])]).await.is_some());
		assert_eq!(pause_of(&fetcher, 1).unwrap().1, CLIENT_ERROR_PAUSE * 4);

		// A fetched market is forgotten, so its next client error pauses it as the first one
		// did.
		assert_eq!(fetch_once(&fetcher, &[market(1, &[(0, &healthy)])]).await, None);
		assert!(pause_of(&fetcher, 1).is_none());
		fetch_once(&fetcher, &[market(1, &[(0, &client_error)])]).await;
		assert_eq!(pause_of(&fetcher, 1).unwrap().1, CLIENT_ERROR_PAUSE * 2);
	}

	#[tokio::test]
	async fn pause_of_a_market_that_is_not_fetched_anymore_is_forgotten() {
		let client_error = serve(451, vec![]).await;
		let healthy = serve(200, vec![]).await;
		let fetcher = Fetcher::plain_http();

		fetch_once(&fetcher, &[market(1, &[(0, &client_error)])]).await;
		assert!(pause_of(&fetcher, 1).is_some());
		fetch_once(&fetcher, &[market(2, &[(0, &healthy)])]).await;
		assert!(pause_of(&fetcher, 1).is_none());
	}

	#[tokio::test]
	async fn server_error_does_not_pause_a_market() {
		let broken = serve(500, vec![]).await;
		let markets = vec![market(1, &[(0, &broken)])];
		let fetcher = Fetcher::plain_http();
		for _ in 0..2 {
			let (tx, _rx) = mpsc::unbounded();
			let deadline = Instant::now() + Duration::from_secs(5);
			let failures = fetcher.fetch_markets(&markets, deadline, tx).await;
			assert!(matches!(failures[0].1, MarketFailure::Query { .. }));
		}
	}

	/// A loopback HTTP server answering every request with `status`, and the number of requests
	/// it received.
	async fn serve_counting(status: u16) -> (Uri, Arc<std::sync::atomic::AtomicUsize>) {
		use hyper::{server::conn::http1, service::service_fn};
		use hyper_util::rt::TokioIo;
		use std::sync::atomic::{AtomicUsize, Ordering};
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let requests = Arc::new(AtomicUsize::new(0));
		let counter = requests.clone();
		tokio::spawn(async move {
			loop {
				let (stream, _) = listener.accept().await.unwrap();
				let counter = counter.clone();
				tokio::spawn(async move {
					let service = service_fn(move |_req| {
						counter.fetch_add(1, Ordering::SeqCst);
						async move {
							Ok::<_, std::convert::Infallible>(
								Response::builder()
									.status(status)
									.body(Full::new(Bytes::new()))
									.unwrap(),
							)
						}
					});
					let _ =
						http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
				});
			}
		});
		(format!("http://{addr}/").parse().unwrap(), requests)
	}

	#[tokio::test]
	async fn paused_market_is_not_queried() {
		use std::sync::atomic::Ordering;
		let (client_error, requests) = serve_counting(429).await;
		let markets = vec![market(1, &[(0, &client_error)])];
		let fetcher = Fetcher::plain_http();

		for _ in 0..3 {
			fetch_once(&fetcher, &markets).await;
		}
		assert_eq!(requests.load(Ordering::SeqCst), 1);

		end_pause(&fetcher, 1);
		for _ in 0..3 {
			fetch_once(&fetcher, &markets).await;
		}
		assert_eq!(requests.load(Ordering::SeqCst), 2);
	}

	#[tokio::test]
	async fn only_client_errors_pause_a_market() {
		let fetcher = Fetcher::plain_http();
		for status in [400, 404, 429, 451, 499] {
			let server = serve(status, vec![]).await;
			let failure = fetch_once(&fetcher, &[market(1, &[(0, &server)])]).await;
			assert!(matches!(failure, Some(MarketFailure::Query { .. })), "{status}");
			assert!(pause_of(&fetcher, 1).is_some(), "{status} pauses");
			fetcher.paused.lock().clear();
		}
		for status in [301, 399, 500, 503, 599] {
			let server = serve(status, vec![]).await;
			let failure = fetch_once(&fetcher, &[market(1, &[(0, &server)])]).await;
			assert!(matches!(failure, Some(MarketFailure::Query { .. })), "{status}");
			assert!(pause_of(&fetcher, 1).is_none(), "{status} does not pause");
		}
	}

	#[tokio::test]
	async fn failures_without_a_status_do_not_pause_a_market() {
		let fetcher = Fetcher::plain_http();
		let error_of = |failure| match failure {
			Some(MarketFailure::Query { error, .. }) => error,
			other => panic!("unexpected {other:?}"),
		};

		// The request times out.
		let slow = serve_after(200, vec![], Duration::from_secs(10)).await;
		let mut timing_out = market(1, &[(0, &slow)]);
		timing_out.queries[0].request.timeout_ms = 200;
		assert_eq!(error_of(fetch_once(&fetcher, &[timing_out]).await), FetchError::Timeout);

		// The response is too large.
		let large = serve(200, vec![b'x'; 1_000]).await;
		let mut too_large = market(1, &[(0, &large)]);
		too_large.queries[0].request.max_response_bytes = 999;
		assert_eq!(error_of(fetch_once(&fetcher, &[too_large]).await), FetchError::TooLarge);

		// Nothing listens on the port.
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let closed: Uri = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		drop(listener);
		let error = error_of(fetch_once(&fetcher, &[market(1, &[(0, &closed)])]).await);
		assert!(matches!(error, FetchError::Transport(_)), "{error:?}");

		// The tick deadline passes first.
		let (tx, _rx) = mpsc::unbounded();
		let deadline = Instant::now() + Duration::from_millis(200);
		let failures = fetcher.fetch_markets(&[market(1, &[(0, &slow)])], deadline, tx).await;
		assert_eq!(failures, vec![(MarketId(1), MarketFailure::Deadline)]);

		assert!(fetcher.paused.lock().is_empty());
	}

	#[tokio::test]
	async fn paused_market_does_not_hold_back_other_markets() {
		let client_error = serve(451, vec![]).await;
		let healthy = serve(200, b"ok".to_vec()).await;
		let markets = vec![market(1, &[(0, &client_error)]), market(2, &[(0, &healthy)])];
		let fetcher = Fetcher::plain_http();

		for paused in [false, true] {
			let (tx, mut rx) = mpsc::unbounded();
			let deadline = Instant::now() + Duration::from_secs(5);
			let failures = fetcher.fetch_markets(&markets, deadline, tx).await;

			assert_eq!(failures.len(), 1);
			assert_eq!(failures[0].0, MarketId(1));
			assert_eq!(failures[0].1 == MarketFailure::Paused, paused);
			let complete = drain(&mut rx);
			assert_eq!(complete.len(), 1);
			assert_eq!(complete[0].market, MarketId(2));
			// The fetched market has no pause, and does not clear the pause of the other one.
			assert!(pause_of(&fetcher, 1).is_some());
			assert!(pause_of(&fetcher, 2).is_none());
		}
	}

	#[tokio::test]
	async fn client_error_on_one_query_pauses_the_market() {
		let healthy = serve(200, b"ok".to_vec()).await;
		let client_error = serve(404, vec![]).await;
		let markets = vec![market(1, &[(0, &healthy), (1, &client_error)])];
		let fetcher = Fetcher::plain_http();

		assert!(matches!(
			fetch_once(&fetcher, &markets).await,
			Some(MarketFailure::Query { tag: QueryTag(1), error: FetchError::Status(404), .. })
		));
		assert_eq!(fetch_once(&fetcher, &markets).await, Some(MarketFailure::Paused));
	}

	#[tokio::test]
	async fn pause_is_shared_by_the_clones_of_a_fetcher() {
		let client_error = serve(451, vec![]).await;
		let markets = vec![market(1, &[(0, &client_error)])];
		let fetcher = Fetcher::plain_http();

		// Every tick fetches with its own clone.
		assert!(matches!(
			fetch_once(&fetcher.clone(), &markets).await,
			Some(MarketFailure::Query { .. })
		));
		assert_eq!(fetch_once(&fetcher.clone(), &markets).await, Some(MarketFailure::Paused));
	}

	#[test]
	fn pause_is_over_at_its_end() {
		let now = Instant::now();
		let mut pause = Pause::new(now);
		assert!(!pause.is_over(now));
		assert!(!pause.is_over(now + CLIENT_ERROR_PAUSE - Duration::from_millis(1)));
		assert!(pause.is_over(now + CLIENT_ERROR_PAUSE));

		// The second pause is twice as long, counted from the second client error.
		let later = now + Duration::from_secs(300);
		pause.extend(later);
		assert!(!pause.is_over(later + CLIENT_ERROR_PAUSE * 2 - Duration::from_millis(1)));
		assert!(pause.is_over(later + CLIENT_ERROR_PAUSE * 2));
	}

	#[tokio::test]
	async fn deadline_abandons_slow_markets() {
		let fast = serve(200, b"fast".to_vec()).await;
		let slow = serve_after(200, b"slow".to_vec(), Duration::from_secs(10)).await;
		let markets = vec![market(1, &[(0, &fast)]), market(2, &[(0, &fast), (1, &slow)])];
		let (tx, mut rx) = mpsc::unbounded();
		let fetcher = Fetcher::plain_http();
		let started = Instant::now();
		let failures = fetcher.fetch_markets(&markets, started + Duration::from_secs(1), tx).await;

		assert!(started.elapsed() < Duration::from_secs(3), "returned at the deadline");
		let complete = drain(&mut rx);
		assert_eq!(complete.len(), 1);
		assert_eq!(complete[0].market, MarketId(1));
		assert_eq!(failures, vec![(MarketId(2), MarketFailure::Deadline)]);
	}

	#[tokio::test]
	async fn markets_complete_in_response_order() {
		let fast = serve(200, b"fast".to_vec()).await;
		let slow = serve_after(200, b"slow".to_vec(), Duration::from_millis(300)).await;
		let markets = vec![market(1, &[(0, &slow)]), market(2, &[(0, &fast)])];
		let (tx, mut rx) = mpsc::unbounded();
		let failures = Fetcher::plain_http()
			.fetch_markets(&markets, Instant::now() + Duration::from_secs(5), tx)
			.await;
		assert!(failures.is_empty());
		let complete = drain(&mut rx);
		assert_eq!(
			complete.iter().map(|r| r.market).collect::<Vec<_>>(),
			vec![MarketId(2), MarketId(1)]
		);
	}

	#[tokio::test]
	async fn timeout_is_enforced() {
		// A listener that accepts but never answers.
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let uri: Uri = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		tokio::spawn(async move {
			let _keep = listener.accept().await;
			std::future::pending::<()>().await;
		});
		let fetcher = Fetcher::new(Metrics::default()).unwrap();
		let mut r = request("x.io", "/p", &[]);
		r.timeout_ms = 200;
		assert_eq!(fetcher.send(uri, &r).await, Err(FetchError::Timeout));
	}

	#[tokio::test]
	async fn new_connections_are_recorded() {
		let uri = serve(200, b"ok".to_vec()).await;
		let metrics = Metrics::register(Some(&prometheus_endpoint::Registry::new()));
		let fetcher = Fetcher::new(metrics.clone()).unwrap();
		let r = request("x.io", "/p", &[]);
		// The second request reuses the connection of the first.
		fetcher.send(uri.clone(), &r).await.unwrap();
		fetcher.send(uri, &r).await.unwrap();
		assert_eq!(metrics.connections("127.0.0.1", "ok"), 1);

		// Nothing listens on the port of a listener that was dropped.
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let closed: Uri = format!("http://{}/", listener.local_addr().unwrap()).parse().unwrap();
		drop(listener);
		assert!(matches!(fetcher.send(closed, &r).await, Err(FetchError::Transport(_))));
		assert!(metrics.connections("127.0.0.1", "error") >= 1);
	}

	#[tokio::test]
	async fn cancelled_connection_is_recorded() {
		/// A connector that never connects.
		struct Hanging;
		impl Service<Uri> for Hanging {
			type Response = ();
			type Error = ();
			type Future = std::future::Pending<Result<(), ()>>;

			fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), ()>> {
				Poll::Ready(Ok(()))
			}

			fn call(&mut self, _: Uri) -> Self::Future {
				std::future::pending()
			}
		}
		let metrics = Metrics::register(Some(&prometheus_endpoint::Registry::new()));
		let mut connector = MeteredConnector { inner: Hanging, metrics: metrics.clone() };
		let connecting = connector.call("https://x.io/".parse().unwrap());
		// The request timed out and dropped the attempt.
		assert!(tokio::time::timeout(Duration::from_millis(10), connecting).await.is_err());
		assert_eq!(metrics.connections("x.io", "cancelled"), 1);
	}
}
