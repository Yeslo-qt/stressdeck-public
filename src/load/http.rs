//! HTTP load generator for mode 2 (Direct App Load).
//!
//! Security: only loopback targets are allowed. The URL is parsed and every
//! resolved address is checked before any request is sent; resolved addresses
//! are pinned in the client, and redirects and proxies are disabled.
//!
//! Requests are issued by a fixed-rate schedule. Latency is measured from the
//! planned send moment to the fully read response, so scheduler delays are
//! included. Slots that cannot be issued are counted as missed.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hdrhistogram::Histogram;
use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use tokio::sync::{Semaphore, watch};
use tokio::time::MissedTickBehavior;

use super::{HttpStats, LatencyStats, LoadError, LoadGenerator, LoadStats};
use crate::config::{MAX_CONCURRENCY, MAX_RPS, MAX_TIMEOUT_SECS};

const HTTP_RUNTIME_THREADS: usize = 2;
const PROBE_INTERVAL: Duration = Duration::from_secs(1);
const USER_AGENT: &str = "stressdeck/0.1";

/// Parameters of the HTTP load (mode 2).
#[derive(Debug, Clone, PartialEq)]
pub struct HttpParams {
    pub url: String,
    pub rps: f64,
    pub concurrency: usize,
    pub timeout: Duration,
}

/// Checks that `raw` is an `http://` URL whose resolved addresses are all
/// loopback. Performs DNS resolution, so call it before starting any load.
pub fn validate_url(raw: &str) -> Result<(), LoadError> {
    resolve_target(raw).map(|_| ())
}

#[derive(Debug, Clone)]
struct HttpTarget {
    url: Url,
    host: String,
    is_domain: bool,
    addresses: Vec<SocketAddr>,
}

fn resolve_target(raw: &str) -> Result<HttpTarget, LoadError> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(LoadError::InvalidUrl("пустой URL".to_string()));
    }
    let url = Url::parse(text).map_err(|error| LoadError::InvalidUrl(error.to_string()))?;
    let scheme = url.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(LoadError::InvalidUrl(format!(
            "ожидается http:// или https://, получено «{scheme}://»"
        )));
    }
    let host = url
        .host_str()
        .ok_or_else(|| LoadError::InvalidUrl("в URL нет хоста".to_string()))?;
    let bare = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = url
        .port_or_known_default()
        .ok_or_else(|| LoadError::InvalidUrl("не удалось определить порт".to_string()))?;

    let (is_domain, addresses) = match bare.parse::<IpAddr>() {
        Ok(ip) => (false, vec![SocketAddr::new(ip, port)]),
        Err(_) => {
            let resolved =
                (bare.as_str(), port)
                    .to_socket_addrs()
                    .map_err(|error| LoadError::Resolve {
                        host: bare.clone(),
                        message: error.to_string(),
                    })?;
            (true, resolved.collect::<Vec<SocketAddr>>())
        }
    };
    if addresses.is_empty() {
        return Err(LoadError::NoAddresses { host: bare });
    }
    for address in &addresses {
        if !address.ip().is_loopback() {
            return Err(LoadError::NonLoopbackUrl {
                host: bare,
                address: address.to_string(),
            });
        }
    }
    if scheme != "http" {
        return Err(LoadError::UnsupportedScheme(scheme.to_string()));
    }

    Ok(HttpTarget {
        url,
        host: bare,
        is_domain,
        addresses,
    })
}

fn validate_params(params: &HttpParams) -> Result<(), LoadError> {
    if !params.rps.is_finite() || params.rps <= 0.0 || params.rps > MAX_RPS {
        return Err(LoadError::InvalidParameters(format!(
            "RPS: должно быть больше 0 и не больше {MAX_RPS}"
        )));
    }
    if params.concurrency == 0 || params.concurrency > MAX_CONCURRENCY {
        return Err(LoadError::InvalidParameters(format!(
            "потоки: от 1 до {MAX_CONCURRENCY}"
        )));
    }
    if params.timeout.is_zero() || params.timeout > Duration::from_secs(MAX_TIMEOUT_SECS) {
        return Err(LoadError::InvalidParameters(format!(
            "таймаут: от 1 до {MAX_TIMEOUT_SECS} с"
        )));
    }
    Ok(())
}

fn build_client(target: &HttpTarget, timeout: Duration) -> Result<Client, LoadError> {
    let builder = Client::builder()
        .redirect(Policy::none())
        .no_proxy()
        .http1_only()
        .timeout(timeout)
        .connect_timeout(timeout)
        .user_agent(USER_AGENT);
    let builder = if target.is_domain {
        builder.resolve_to_addrs(&target.host, &target.addresses)
    } else {
        builder
    };
    builder
        .build()
        .map_err(|error| LoadError::HttpClient(error.to_string()))
}

struct Metrics {
    started: Instant,
    finished_elapsed: Option<Duration>,
    succeeded: u64,
    timeouts: u64,
    connect_errors: u64,
    request_errors: u64,
    status_errors: u64,
    missed: u64,
    status_counts: BTreeMap<u16, u64>,
    histogram: Histogram<u64>,
    probe_latency_ms: Option<f64>,
    probe_errors: u64,
}

impl Metrics {
    fn new() -> Result<Self, hdrhistogram::CreationError> {
        Ok(Self {
            started: Instant::now(),
            finished_elapsed: None,
            succeeded: 0,
            timeouts: 0,
            connect_errors: 0,
            request_errors: 0,
            status_errors: 0,
            missed: 0,
            status_counts: BTreeMap::new(),
            histogram: Histogram::<u64>::new(3)?,
            probe_latency_ms: None,
            probe_errors: 0,
        })
    }
}

struct HttpShared {
    metrics: Mutex<Metrics>,
}

struct HttpRun {
    stop_tx: watch::Sender<bool>,
    handle: Option<JoinHandle<()>>,
    shared: Arc<HttpShared>,
}

pub struct HttpLoad {
    params: HttpParams,
    target: HttpTarget,
    client: Client,
    run: Option<HttpRun>,
    last: Option<HttpStats>,
}

impl HttpLoad {
    /// Validates URL and parameters, resolves addresses and builds the client.
    /// No network request is sent here.
    pub fn new(params: HttpParams) -> Result<Self, LoadError> {
        validate_params(&params)?;
        let target = resolve_target(&params.url)?;
        let client = build_client(&target, params.timeout)?;
        Ok(Self {
            params,
            target,
            client,
            run: None,
            last: None,
        })
    }
}

impl LoadGenerator for HttpLoad {
    fn start(&mut self) -> Result<(), LoadError> {
        if self.run.is_some() {
            return Err(LoadError::AlreadyRunning);
        }
        validate_params(&self.params)?;

        let metrics = Metrics::new().map_err(|error| LoadError::Histogram(error.to_string()))?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let shared = Arc::new(HttpShared {
            metrics: Mutex::new(metrics),
        });
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(HTTP_RUNTIME_THREADS)
            .thread_name("stressdeck-http-rt")
            .enable_all()
            .build()
            .map_err(|error| LoadError::HttpRuntime(error.to_string()))?;

        let client = self.client.clone();
        let target = self.target.clone();
        let params = self.params.clone();
        let thread_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("stressdeck-http".to_string())
            .spawn(move || {
                runtime.block_on(run_http(client, target, params, thread_shared, stop_rx));
            })?;

        self.run = Some(HttpRun {
            stop_tx,
            handle: Some(handle),
            shared,
        });
        self.last = None;
        Ok(())
    }

    fn stop(&mut self) {
        if let Some(mut run) = self.run.take() {
            let _ = run.stop_tx.send(true);
            if let Some(handle) = run.handle.take() {
                let _ = handle.join();
            }
            self.last = Some(build_stats(&run.shared, &self.params, false));
        }
    }

    fn stats(&self) -> LoadStats {
        let stats = match &self.run {
            Some(run) => build_stats(&run.shared, &self.params, true),
            None => self
                .last
                .clone()
                .unwrap_or_else(|| HttpStats::empty(self.params.rps)),
        };
        LoadStats::Http(stats)
    }
}

impl Drop for HttpLoad {
    fn drop(&mut self) {
        <Self as LoadGenerator>::stop(self);
    }
}

async fn run_http(
    client: Client,
    target: HttpTarget,
    params: HttpParams,
    shared: Arc<HttpShared>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let period = Duration::from_secs_f64(1.0 / params.rps);
    let semaphore = Arc::new(Semaphore::new(params.concurrency));
    let probe_handle = tokio::spawn(probe_loop(
        client.clone(),
        target.url.clone(),
        Arc::clone(&shared),
        stop_rx.clone(),
    ));

    let mut next_slot = tokio::time::Instant::now();
    loop {
        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep_until(next_slot) => {}
        }
        if *stop_rx.borrow() {
            break;
        }

        let slot = next_slot;
        next_slot += period;

        match Arc::clone(&semaphore).try_acquire_owned() {
            Ok(permit) => {
                let client = client.clone();
                let url = target.url.clone();
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    let outcome = execute_request(&client, url).await;
                    let latency_us = tokio::time::Instant::now()
                        .saturating_duration_since(slot)
                        .as_micros()
                        .min(u128::from(u64::MAX)) as u64;
                    match outcome {
                        RequestOutcome::Success => record_success(&shared, latency_us),
                        RequestOutcome::Status(code) => record_status(&shared, code),
                        RequestOutcome::Failure(kind) => record_failure(&shared, kind),
                    }
                    drop(permit);
                });
            }
            Err(_) => record_missed(&shared, 1),
        }

        // If the scheduler falls behind, skip overdue slots instead of firing
        // a burst, and account for them as missed.
        let behind = tokio::time::Instant::now().saturating_duration_since(next_slot);
        let period_secs = period.as_secs_f64();
        if period_secs > 0.0 && behind >= period {
            let skipped = (behind.as_secs_f64() / period_secs).floor() as u64;
            if skipped > 0 {
                let skipped = skipped.min(u64::from(u32::MAX));
                record_missed(&shared, skipped);
                next_slot += period.saturating_mul(skipped as u32);
            }
        }
    }
    probe_handle.abort();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureKind {
    Timeout,
    Connect,
    Request,
}

enum RequestOutcome {
    Success,
    Status(u16),
    Failure(FailureKind),
}

async fn execute_request(client: &Client, url: Url) -> RequestOutcome {
    match client.get(url).send().await {
        Ok(response) => {
            let status = response.status();
            match response.bytes().await {
                Ok(_) if status.is_success() => RequestOutcome::Success,
                Ok(_) => RequestOutcome::Status(status.as_u16()),
                Err(error) => RequestOutcome::Failure(classify_error(&error)),
            }
        }
        Err(error) => RequestOutcome::Failure(classify_error(&error)),
    }
}

fn classify_error(error: &reqwest::Error) -> FailureKind {
    if error.is_timeout() {
        FailureKind::Timeout
    } else if error.is_connect() {
        FailureKind::Connect
    } else {
        FailureKind::Request
    }
}

async fn probe_loop(
    client: Client,
    url: Url,
    shared: Arc<HttpShared>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(PROBE_INTERVAL);
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {}
        }
        if *stop_rx.borrow() {
            break;
        }

        let request = probe_once(&client, url.clone());
        tokio::select! {
            biased;
            changed = stop_rx.changed() => {
                if changed.is_err() || *stop_rx.borrow() {
                    break;
                }
            }
            result = request => {
                let mut metrics = lock_metrics(&shared);
                match result {
                    Some(duration) => {
                        metrics.probe_latency_ms = Some(duration.as_secs_f64() * 1000.0);
                    }
                    None => {
                        metrics.probe_latency_ms = None;
                        metrics.probe_errors = metrics.probe_errors.saturating_add(1);
                    }
                }
            }
        }
    }
}

async fn probe_once(client: &Client, url: Url) -> Option<Duration> {
    let started = tokio::time::Instant::now();
    let response = client.get(url).send().await.ok()?;
    let status = response.status();
    let _ = response.bytes().await.ok()?;
    if status.is_success() {
        Some(started.elapsed())
    } else {
        None
    }
}

fn lock_metrics(shared: &HttpShared) -> MutexGuard<'_, Metrics> {
    match shared.metrics.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn record_success(shared: &HttpShared, latency_us: u64) {
    let mut metrics = lock_metrics(shared);
    metrics.succeeded = metrics.succeeded.saturating_add(1);
    let _ = metrics.histogram.record(latency_us.max(1));
}

fn record_status(shared: &HttpShared, code: u16) {
    let mut metrics = lock_metrics(shared);
    metrics.status_errors = metrics.status_errors.saturating_add(1);
    let counter = metrics.status_counts.entry(code).or_insert(0);
    *counter = counter.saturating_add(1);
}

fn record_failure(shared: &HttpShared, kind: FailureKind) {
    let mut metrics = lock_metrics(shared);
    match kind {
        FailureKind::Timeout => {
            metrics.timeouts = metrics.timeouts.saturating_add(1);
        }
        FailureKind::Connect => {
            metrics.connect_errors = metrics.connect_errors.saturating_add(1);
        }
        FailureKind::Request => {
            metrics.request_errors = metrics.request_errors.saturating_add(1);
        }
    }
}

fn record_missed(shared: &HttpShared, count: u64) {
    let mut metrics = lock_metrics(shared);
    metrics.missed = metrics.missed.saturating_add(count);
}

fn build_stats(shared: &HttpShared, params: &HttpParams, running: bool) -> HttpStats {
    let metrics = lock_metrics(shared);
    let elapsed = metrics
        .finished_elapsed
        .unwrap_or_else(|| metrics.started.elapsed());
    let errors = metrics
        .timeouts
        .saturating_add(metrics.connect_errors)
        .saturating_add(metrics.request_errors)
        .saturating_add(metrics.status_errors);
    let accounted = metrics
        .succeeded
        .saturating_add(errors)
        .saturating_add(metrics.missed);
    let failed = errors.saturating_add(metrics.missed);
    let error_ratio = if accounted == 0 {
        0.0
    } else {
        failed as f64 / accounted as f64
    };
    let elapsed_secs = elapsed.as_secs_f64();
    let actual_rps = if elapsed_secs > 0.0 {
        metrics.succeeded.saturating_add(errors) as f64 / elapsed_secs
    } else {
        0.0
    };
    let latency = if metrics.histogram.is_empty() {
        None
    } else {
        Some(LatencyStats {
            p50_us: metrics.histogram.value_at_quantile(0.50),
            p95_us: metrics.histogram.value_at_quantile(0.95),
            p99_us: metrics.histogram.value_at_quantile(0.99),
            max_us: metrics.histogram.max(),
        })
    };

    HttpStats {
        running,
        target_rps: params.rps,
        actual_rps,
        succeeded: metrics.succeeded,
        errors,
        missed: metrics.missed,
        timeouts: metrics.timeouts,
        connect_errors: metrics.connect_errors,
        request_errors: metrics.request_errors,
        status_errors: metrics.status_errors,
        status_counts: metrics
            .status_counts
            .iter()
            .map(|(code, count)| (*code, *count))
            .collect(),
        error_ratio,
        latency,
        probe_latency_ms: metrics.probe_latency_ms,
        probe_errors: metrics.probe_errors,
        elapsed,
    }
}

#[cfg(test)]
mod tests {
    use std::io::{ErrorKind, Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[derive(Clone, Copy)]
    enum ResponseMode {
        Ok,
        Status(u16),
        Stall,
    }

    struct TestServer {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<JoinHandle<()>>,
    }

    impl TestServer {
        fn start(mode: ResponseMode) -> Self {
            let listener =
                TcpListener::bind("127.0.0.1:0").expect("тестовый сервер должен открыть порт");
            let addr = listener
                .local_addr()
                .expect("адрес тестового сервера должен быть доступен");
            listener
                .set_nonblocking(true)
                .expect("nonblocking должен включиться");
            let stop = Arc::new(AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !thread_stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                            let mut buffer = [0_u8; 1024];
                            let _ = stream.read(&mut buffer);
                            match mode {
                                ResponseMode::Ok => {
                                    let _ = stream.write_all(
                                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                                    );
                                }
                                ResponseMode::Status(code) => {
                                    let response = format!(
                                        "HTTP/1.1 {code} Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                    );
                                    let _ = stream.write_all(response.as_bytes());
                                }
                                ResponseMode::Stall => {
                                    thread::sleep(Duration::from_millis(1500));
                                }
                            }
                            let _ = stream.flush();
                        }
                        Err(error) if error.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                stop,
                handle: Some(handle),
            }
        }

        fn url(&self) -> String {
            format!("http://{}/", self.addr)
        }

        fn stop_now(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop_now();
        }
    }

    fn params(url: String, rps: f64, concurrency: usize, timeout_ms: u64) -> HttpParams {
        HttpParams {
            url,
            rps,
            concurrency,
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    fn http_stats(load: &HttpLoad) -> HttpStats {
        match load.stats() {
            LoadStats::Http(stats) => stats,
            other => panic!("ожидалась статистика HTTP, получено {other:?}"),
        }
    }

    fn wait_for<F: FnMut() -> bool>(mut predicate: F) -> bool {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        false
    }

    #[test]
    fn url_validation_accepts_only_loopback_http() {
        let ipv4 = resolve_target("http://127.0.0.1:8080/path?q=1");
        match ipv4 {
            Ok(target) => {
                assert!(!target.is_domain);
                assert_eq!(
                    target.addresses,
                    vec!["127.0.0.1:8080".parse().expect("addr")]
                );
            }
            Err(error) => panic!("loopback IPv4 должен приниматься: {error}"),
        }

        let ipv6 = resolve_target("http://[::1]:9090/");
        match ipv6 {
            Ok(target) => {
                assert_eq!(target.addresses, vec!["[::1]:9090".parse().expect("addr")]);
            }
            Err(error) => panic!("loopback IPv6 должен приниматься: {error}"),
        }

        for rejected in [
            "http://192.168.1.10:8080/",
            "http://10.0.0.1/",
            "http://0.0.0.0:8080/",
            "http://8.8.8.8/",
        ] {
            match resolve_target(rejected) {
                Err(LoadError::NonLoopbackUrl { .. }) => {}
                other => panic!("{rejected} должен отклоняться как не-loopback: {other:?}"),
            }
        }

        match resolve_target("https://example.com/") {
            Err(LoadError::NonLoopbackUrl { .. }) | Err(LoadError::Resolve { .. }) => {}
            other => panic!("example.com должен отклоняться до запросов: {other:?}"),
        }

        match resolve_target("https://127.0.0.1:8443/") {
            Err(LoadError::UnsupportedScheme(scheme)) => assert_eq!(scheme, "https"),
            other => panic!("https должен отклоняться явной ошибкой схемы: {other:?}"),
        }

        for invalid in ["", "not a url", "ftp://127.0.0.1/", "http:///path"] {
            assert!(
                resolve_target(invalid).is_err(),
                "{invalid} должен считаться некорректным URL"
            );
        }

        assert!(validate_url("http://127.0.0.1:1/").is_ok());
        assert!(validate_url("https://example.com/").is_err());
    }

    #[test]
    fn http_load_rejects_invalid_parameters() {
        let valid_url = "http://127.0.0.1:1/".to_string();
        for bad in [
            params(valid_url.clone(), 0.0, 1, 1000),
            params(valid_url.clone(), f64::NAN, 1, 1000),
            params(valid_url.clone(), 10.0, 0, 1000),
            params(valid_url.clone(), 10.0, 1, 0),
            params("not a url".to_string(), 10.0, 1, 1000),
        ] {
            assert!(
                HttpLoad::new(bad).is_err(),
                "некорректные параметры HTTP должны отклоняться"
            );
        }
    }

    #[test]
    fn http_load_collects_rps_latency_and_probe() {
        let server = TestServer::start(ResponseMode::Ok);
        let mut load = HttpLoad::new(params(server.url(), 20.0, 2, 1000))
            .expect("loopback-параметры должны приниматься");
        assert!(load.start().is_ok());

        assert!(wait_for(|| {
            let stats = http_stats(&load);
            stats.succeeded >= 3 && stats.probe_latency_ms.is_some()
        }));
        let running = http_stats(&load);
        assert!(running.running);
        assert!(running.latency.is_some());
        assert_eq!(running.errors, 0);
        assert_eq!(running.missed, 0);
        assert_eq!(running.error_ratio, 0.0);
        assert!(running.actual_rps > 0.0);
        if let Some(latency) = running.latency {
            assert!(latency.p50_us <= latency.p95_us);
            assert!(latency.p95_us <= latency.p99_us);
            assert!(latency.p99_us <= latency.max_us);
            assert!(latency.p50_us >= 1);
        }

        let started = Instant::now();
        load.stop();
        assert!(started.elapsed() < Duration::from_secs(1));
        let stopped = http_stats(&load);
        assert!(!stopped.running);
        assert!(stopped.succeeded >= running.succeeded);
        assert!(stopped.latency.is_some());
    }

    #[test]
    fn server_stop_produces_errors_instead_of_panic() {
        let mut server = TestServer::start(ResponseMode::Ok);
        let mut load = HttpLoad::new(params(server.url(), 50.0, 2, 1000))
            .expect("loopback-параметры должны приниматься");
        assert!(load.start().is_ok());
        assert!(wait_for(|| http_stats(&load).succeeded >= 2));

        server.stop_now();
        assert!(wait_for(|| {
            let stats = http_stats(&load);
            stats.errors >= 1 && stats.error_ratio > 0.0
        }));
        let stats = http_stats(&load);
        assert!(stats.errors > 0);
        assert!(stats.succeeded >= 2);
        assert!(stats.error_ratio > 0.0);
        load.stop();
        let stopped = http_stats(&load);
        assert!(!stopped.running);
        assert!(stopped.errors > 0);
    }

    #[test]
    fn http_error_statuses_are_counted_by_code() {
        let server = TestServer::start(ResponseMode::Status(503));
        let mut load = HttpLoad::new(params(server.url(), 20.0, 2, 1000))
            .expect("loopback-параметры должны приниматься");
        assert!(load.start().is_ok());
        assert!(wait_for(|| http_stats(&load).status_errors >= 2));
        let stats = http_stats(&load);
        assert_eq!(stats.succeeded, 0);
        assert_eq!(stats.latency, None);
        assert_eq!(stats.error_ratio, 1.0);
        assert_eq!(stats.status_counts, vec![(503, stats.status_errors)]);
        load.stop();
    }

    #[test]
    fn stalled_server_is_counted_as_timeouts() {
        let server = TestServer::start(ResponseMode::Stall);
        let mut load = HttpLoad::new(params(server.url(), 2.0, 1, 200))
            .expect("loopback-параметры должны приниматься");
        assert!(load.start().is_ok());
        assert!(wait_for(|| http_stats(&load).timeouts >= 1));
        let stats = http_stats(&load);
        assert!(stats.timeouts >= 1);
        assert_eq!(stats.succeeded, 0);
        load.stop();
    }
}
