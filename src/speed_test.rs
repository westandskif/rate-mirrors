extern crate byte_unit;
extern crate reqwest;
use crate::config::{Config, speed_test_client};
use crate::countries::{Country, CountryCode, LinkTo};
use crate::mirror::Mirror;
use byte_unit::{Byte, UnitType};
use futures::future::join_all;
use reqwest::Error as ReqwestError;
use std::cmp;
use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::From;
use std::fmt;
use std::sync::mpsc::Sender;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;
use tokio::sync::Semaphore;
use url::Host;

pub struct SpeedTestResult {
    pub elapsed: Duration,
    pub speed: f64,
    pub connection_time: Duration,
    pub item: Mirror,
    pub is_cdn_edge: bool,
}
impl SpeedTestResult {
    pub fn new(
        item: Mirror,
        bytes_downloaded: usize,
        elapsed: Duration,
        connection_time: Duration,
        is_cdn_edge: bool,
    ) -> SpeedTestResult {
        SpeedTestResult {
            item,
            elapsed,
            connection_time,
            speed: bytes_downloaded as f64 / elapsed.as_secs_f64(),
            is_cdn_edge,
        }
    }

    pub fn fmt_speed(&self) -> String {
        let speed = Byte::from_f64(self.speed).unwrap();
        format!("{:.1}/s", speed.get_appropriate_unit(UnitType::Decimal))
    }

    fn fmt_duration(d: &Duration) -> String {
        if d.as_secs() == 0 {
            format!("{}ms", d.as_millis())
        } else {
            format!("{:.2}s", d.as_secs_f64())
        }
    }

    pub fn fmt_elapsed(&self) -> String {
        Self::fmt_duration(&self.elapsed)
    }

    pub fn fmt_connection_time(&self) -> String {
        Self::fmt_duration(&self.connection_time)
    }
}

impl fmt::Debug for SpeedTestResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(country) = self.item.country {
            write!(f, "[{}] ", country.code)?;
        }
        write!(
            f,
            "SpeedTestResult {{ speed: {}; elapsed: {}; connection_time: {} }}",
            self.fmt_speed(),
            self.fmt_elapsed(),
            self.fmt_connection_time(),
        )
    }
}

impl fmt::Display for SpeedTestResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} -> {}", self, self.item.url)
    }
}

pub type SpeedTestResults = Vec<SpeedTestResult>;

#[derive(Debug)]
#[allow(clippy::enum_variant_names)]
pub enum SpeedTestError {
    #[allow(dead_code)]
    ReqwestError(String),
    #[allow(dead_code)]
    RedirectError(String),
    #[allow(dead_code)]
    DownloadError(String),
    #[allow(dead_code)]
    HttpStatusError(u16),
    ConnectTimeoutError,
    TooFewBytesDownloadedError,
}
impl SpeedTestError {
    fn received_http_response(&self) -> bool {
        match self {
            SpeedTestError::ReqwestError(_) | SpeedTestError::ConnectTimeoutError => false,
            SpeedTestError::RedirectError(_)
            | SpeedTestError::DownloadError(_)
            | SpeedTestError::HttpStatusError(_)
            | SpeedTestError::TooFewBytesDownloadedError => true,
        }
    }
}
impl From<ReqwestError> for SpeedTestError {
    fn from(error: ReqwestError) -> Self {
        if error.is_redirect() {
            SpeedTestError::RedirectError(format!("{:?}", error))
        } else {
            SpeedTestError::ReqwestError(format!("{:?}", error))
        }
    }
}

const STAGE2_SEED_TOP_K: usize = 4;
const STAGE2_NEIGHBOR_ORIGIN_TOP_K: usize = 2;

fn parent_domain(domain: &str) -> &str {
    let trimmed = domain.trim_end_matches('.');
    if let Some((_, rest)) = trimmed.split_once('.') {
        if rest.contains('.') {
            return rest;
        }
    }
    trimmed
}

fn mirror_host_port(mirror: &Mirror) -> Option<(String, u16)> {
    let port = mirror.url_to_test.port_or_known_default()?;
    let host = match mirror.url_to_test.host()? {
        Host::Domain(domain) => domain.to_ascii_lowercase(),
        Host::Ipv4(ip) => ip.to_string(),
        Host::Ipv6(ip) => ip.to_string(),
    };
    Some((host, port))
}

fn mirror_parent_domain(mirror: &Mirror) -> Option<String> {
    match mirror.url_to_test.host()? {
        Host::Domain(domain) => Some(parent_domain(&domain.to_ascii_lowercase()).to_string()),
        _ => None,
    }
}

struct CountryQueue {
    total_mirrors: usize,
    untested: VecDeque<Mirror>,
}

fn has_cdn_edge_header(headers: &reqwest::header::HeaderMap) -> bool {
    headers.contains_key("cf-ray")
        || headers.contains_key("x-amz-cf-id")
        || headers.contains_key("x-fastly-request-id")
}

fn is_waf_block_status(err: &SpeedTestError) -> bool {
    matches!(err, SpeedTestError::HttpStatusError(403 | 429))
}

fn prepare_country_queues(
    mirrors: Vec<Mirror>,
    config: &Config,
) -> (
    HashMap<&'static Country, CountryQueue>,
    Vec<Mirror>,
    usize,
    HashMap<String, usize>,
) {
    let mut grouped: HashMap<&'static Country, Vec<Mirror>> = HashMap::new();
    let mut unlabeled_mirrors: Vec<Mirror> = Vec::new();
    for mirror in mirrors {
        match mirror.country {
            Some(country) if !config.is_country_excluded(country.code.as_str()) => {
                grouped.entry(country).or_default().push(mirror);
            }
            Some(_) => {}
            None => unlabeled_mirrors.push(mirror),
        }
    }
    let labeled_mirrors_total: usize = grouped.values().map(Vec::len).sum();
    let parent_country_counts = count_parent_domain_countries(&grouped);

    let mut queues = HashMap::with_capacity(grouped.len());
    for (country, mut mirrors) in grouped {
        let total_mirrors = mirrors.len();
        mirrors.sort_by_cached_key(|m| parent_domain_country_count(m, &parent_country_counts));
        queues.insert(
            country,
            CountryQueue {
                total_mirrors,
                untested: VecDeque::from(mirrors),
            },
        );
    }

    (
        queues,
        unlabeled_mirrors,
        labeled_mirrors_total,
        parent_country_counts,
    )
}

fn count_parent_domain_countries(
    grouped: &HashMap<&'static Country, Vec<Mirror>>,
) -> HashMap<String, usize> {
    let mut parent_country_counts: HashMap<String, usize> = HashMap::new();
    for mirrors in grouped.values() {
        let country_parents: HashSet<String> =
            mirrors.iter().filter_map(mirror_parent_domain).collect();
        for parent in country_parents {
            *parent_country_counts.entry(parent).or_insert(0) += 1;
        }
    }
    parent_country_counts
}

fn parent_domain_country_count(mirror: &Mirror, counts: &HashMap<String, usize>) -> usize {
    mirror_parent_domain(mirror)
        .and_then(|p| counts.get(&p).copied())
        .unwrap_or(1)
        .max(1)
}

fn select_stage1_probes(queue: &CountryQueue) -> Option<(usize, Option<usize>)> {
    let primary = queue.untested.front()?;
    let primary_hp = mirror_host_port(primary);
    let fallback_idx = (1..queue.untested.len())
        .find(|&i| mirror_host_port(&queue.untested[i]) != primary_hp)
        .or_else(|| (queue.untested.len() > 1).then_some(1));

    Some((0, fallback_idx))
}

fn take_stage2_mirrors(
    queue: &mut VecDeque<Mirror>,
    count: usize,
    parent_country_counts: &HashMap<String, usize>,
    blocked_multi_country_parents: &HashSet<String>,
    seen_multi_country_parents: &mut HashSet<String>,
) -> Vec<Mirror> {
    let mut taken = Vec::with_capacity(count.min(queue.len()));
    let mut deferred = Vec::new();
    while taken.len() < count {
        let Some(mirror) = queue.pop_front() else {
            break;
        };
        let multi_parent = mirror_parent_domain(&mirror)
            .filter(|p| parent_country_counts.get(p).copied().unwrap_or(1) > 1);
        if let Some(parent) = multi_parent {
            if blocked_multi_country_parents.contains(&parent)
                || !seen_multi_country_parents.insert(parent)
            {
                deferred.push(mirror);
                continue;
            }
        }
        taken.push(mirror);
    }
    for mirror in deferred.into_iter().rev() {
        queue.push_front(mirror);
    }
    taken
}

async fn test_single_mirror(
    mirror: Mirror,
    client: reqwest::Client,
    config: Arc<Config>,
    semaphore: Arc<Semaphore>,
    tx_progress: Sender<String>,
) -> Result<SpeedTestResult, SpeedTestError> {
    let mut bytes_downloaded: usize = 0;
    let country = mirror.country;
    let country_prefix = || country.map(|c| format!("[{}] ", c.code)).unwrap_or_default();

    let _permit = semaphore.acquire().await.unwrap();

    let started_connecting = Instant::now();
    let mut request = client.get(mirror.url_to_test.as_str());
    if config.max_bytes_per_mirror > 0 {
        request = request.header(
            reqwest::header::RANGE,
            format!("bytes=0-{}", config.max_bytes_per_mirror - 1),
        );
    }
    let response = match tokio::time::timeout(
        Duration::from_millis(config.per_mirror_timeout),
        request.send(),
    )
    .await
    {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => Err(SpeedTestError::ConnectTimeoutError),
    };
    let mut response = match response {
        Ok(r) => r,
        Err(err) => {
            drop(_permit);
            tx_progress
                .send(format!(
                    "{}FAILED TO CONNECT TO {}",
                    country_prefix(),
                    mirror.url_to_test.as_str(),
                ))
                .unwrap();
            return Err(err);
        }
    };
    let status = response.status();
    if !status.is_success() {
        drop(response);
        drop(_permit);
        tx_progress
            .send(format!(
                "{}FAILED TO FETCH (HTTP {}) {}",
                country_prefix(),
                status.as_u16(),
                mirror.url_to_test.as_str(),
            ))
            .unwrap();
        return Err(SpeedTestError::HttpStatusError(status.as_u16()));
    }
    let is_cdn_edge = has_cdn_edge_header(response.headers());
    let connection_time = started_connecting.elapsed();
    let started_ts = Instant::now();
    let mut prev_ts = started_ts;
    let mut speeds: Vec<f64> = Vec::with_capacity(config.eps_checks);
    let mut index = 0;
    let eps_checks_f64 = config.eps_checks as f64;
    let mut filling_up = true;
    let min_per_mirror_duration = Duration::from_millis(config.min_per_mirror);
    let max_per_mirror_duration = Duration::from_millis(config.max_per_mirror);

    let mut now = Instant::now();

    loop {
        let remaining = {
            let total_download_time = now.duration_since(started_ts);
            if total_download_time >= max_per_mirror_duration {
                Duration::ZERO
            } else {
                max_per_mirror_duration - total_download_time
            }
        };
        let chunk = match tokio::time::timeout(remaining, response.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => break,
            Err(_) => break,
            Ok(Err(e)) => {
                drop(response);
                drop(_permit);
                tx_progress
                    .send(format!(
                        "{}FAILED TO DOWNLOAD {}",
                        country_prefix(),
                        mirror.url_to_test.as_str(),
                    ))
                    .unwrap();
                return Err(SpeedTestError::DownloadError(format!("{:?}", e)));
            }
        };
        let chunk_size = chunk.len();
        bytes_downloaded = bytes_downloaded.saturating_add(chunk_size);
        if config.max_bytes_per_mirror > 0 && bytes_downloaded >= config.max_bytes_per_mirror {
            break;
        }

        now = Instant::now();
        let chunk_speed = chunk_size as f64 / now.duration_since(prev_ts).as_secs_f64();
        prev_ts = now;

        let total_download_time = now.duration_since(started_ts);
        if config.eps_checks > 0 {
            if filling_up {
                speeds.push(chunk_speed);
                index = (index + 1) % config.eps_checks;
                if index == 0 {
                    filling_up = false;
                }
            } else {
                speeds[index] = chunk_speed;
                index = (index + 1) % config.eps_checks;
            }
            if bytes_downloaded >= config.min_bytes_per_mirror
                && total_download_time > min_per_mirror_duration
                && speeds.len() == config.eps_checks
            {
                let mean = speeds.iter().sum::<f64>() / eps_checks_f64;
                let variance = speeds
                    .iter()
                    .map(|speed| {
                        let diff = mean - *speed;
                        diff * diff
                    })
                    .sum::<f64>()
                    / eps_checks_f64;
                let std_deviation = variance.sqrt();

                if std_deviation / mean <= config.eps {
                    break;
                }
            }
        }
        if total_download_time >= max_per_mirror_duration {
            break;
        }
    }
    let elapsed = started_ts.elapsed();
    drop(response);
    drop(_permit);

    if bytes_downloaded < config.min_bytes_per_mirror
        || bytes_downloaded == 0
        || elapsed.is_zero()
        || !(bytes_downloaded as f64 / elapsed.as_secs_f64()).is_finite()
    {
        tx_progress
            .send(format!(
                "{}TOO FEW BYTES LOADED {}",
                country_prefix(),
                mirror.url.as_str(),
            ))
            .unwrap();
        return Err(SpeedTestError::TooFewBytesDownloadedError);
    }

    let speed_test_result = SpeedTestResult::new(
        mirror,
        bytes_downloaded,
        elapsed,
        connection_time,
        is_cdn_edge,
    );

    tx_progress
        .send(format!("{:?}", speed_test_result))
        .unwrap();

    Ok(speed_test_result)
}

fn test_mirrors<T: IntoIterator<Item = Mirror>>(
    mirrors: T,
    client: &reqwest::Client,
    config: &Arc<Config>,
    runtime: &Runtime,
    semaphore: Arc<Semaphore>,
    tx_progress: mpsc::Sender<String>,
) -> SpeedTestResults {
    let mut handles = Vec::new();
    for mirror in mirrors {
        handles.push(runtime.spawn(test_single_mirror(
            mirror,
            client.clone(),
            Arc::clone(config),
            Arc::clone(&semaphore),
            mpsc::Sender::clone(&tx_progress),
        )));
    }

    runtime
        .block_on(join_all(handles))
        .into_iter()
        .filter_map(|r| r.ok())
        .filter_map(|r| r.ok())
        .collect()
}

struct Stage1Outcome {
    results: SpeedTestResults,
    blocked_multi_country_parents: HashSet<String>,
    any_http_response: bool,
}

fn run_stage1_sweep(
    map: &mut HashMap<&'static Country, CountryQueue>,
    parent_country_counts: &HashMap<String, usize>,
    client: &reqwest::Client,
    config: &Arc<Config>,
    runtime: &Runtime,
    semaphore: &Arc<Semaphore>,
    tx_progress: &mpsc::Sender<String>,
) -> Stage1Outcome {
    let mut countries: Vec<&'static Country> = map
        .iter()
        .filter(|(_, q)| !q.untested.is_empty())
        .map(|(&c, _)| c)
        .collect();
    if countries.is_empty() {
        return Stage1Outcome {
            results: Vec::new(),
            blocked_multi_country_parents: HashSet::new(),
            any_http_response: false,
        };
    }
    countries.sort_unstable_by_key(|c| c.code);

    let total_countries = countries.len();
    tx_progress
        .send(format!("STAGE 1: PROBING {} COUNTRIES...", total_countries))
        .unwrap();

    let multi_parent_of = |mirror: &Mirror| {
        mirror_parent_domain(mirror)
            .filter(|p| parent_country_counts.get(p).copied().unwrap_or(1) > 1)
    };

    let mut handles = Vec::with_capacity(total_countries);
    for country in countries {
        let queue = &map[country];
        let Some((primary_idx, fallback_idx)) = select_stage1_probes(queue) else {
            continue;
        };
        debug_assert_eq!(primary_idx, 0);
        let primary = queue.untested[primary_idx].clone();
        let primary_hp = mirror_host_port(&primary);
        let primary_multi_parent = multi_parent_of(&primary);
        let fallback = fallback_idx.map(|idx| (idx, queue.untested[idx].clone()));
        let fallback_distinct_host = fallback
            .as_ref()
            .is_some_and(|(_, fb)| mirror_host_port(fb) != primary_hp);
        let fallback_multi_parent = fallback.as_ref().and_then(|(_, fb)| multi_parent_of(fb));
        let client = client.clone();
        let config = Arc::clone(config);
        let semaphore = Arc::clone(semaphore);
        let tx_progress = tx_progress.clone();
        handles.push(runtime.spawn(async move {
            let mut country_results = Vec::with_capacity(2);
            let mut blocked_parents = Vec::new();
            let mut received_http_response = false;
            let run_fallback = match test_single_mirror(
                primary,
                client.clone(),
                Arc::clone(&config),
                Arc::clone(&semaphore),
                tx_progress.clone(),
            )
            .await
            {
                Ok(result) => {
                    received_http_response = true;
                    let need_geo_fallback = result.is_cdn_edge && fallback_distinct_host;
                    country_results.push(result);
                    need_geo_fallback
                }
                Err(err) => {
                    received_http_response |= err.received_http_response();
                    if is_waf_block_status(&err) {
                        if let Some(parent) = primary_multi_parent {
                            blocked_parents.push(parent);
                        }
                    }
                    true
                }
            };

            let attempted_fb_idx = if run_fallback {
                if let Some((fb_idx, fb)) = fallback {
                    match test_single_mirror(fb, client, config, semaphore, tx_progress).await {
                        Ok(result) => {
                            received_http_response = true;
                            country_results.push(result);
                        }
                        Err(err) => {
                            received_http_response |= err.received_http_response();
                            if is_waf_block_status(&err) {
                                if let Some(parent) = fallback_multi_parent {
                                    blocked_parents.push(parent);
                                }
                            }
                        }
                    }
                    Some(fb_idx)
                } else {
                    None
                }
            } else {
                None
            };

            (
                country,
                country_results,
                blocked_parents,
                attempted_fb_idx,
                received_http_response,
            )
        }));
    }

    let mut results = Vec::new();
    let mut blocked_multi_country_parents = HashSet::new();
    let mut any_http_response = false;
    let mut succeeded_countries: usize = 0;
    let mut attempted: Vec<(&'static Country, Option<usize>)> = Vec::with_capacity(handles.len());
    for (
        country,
        country_results,
        blocked_parents,
        attempted_fb_idx,
        country_received_http,
    ) in runtime.block_on(join_all(handles)).into_iter().flatten()
    {
        attempted.push((country, attempted_fb_idx));
        any_http_response |= country_received_http;
        if !country_results.is_empty() {
            succeeded_countries += 1;
            results.extend(country_results);
        }
        blocked_multi_country_parents.extend(blocked_parents);
    }

    for (country, attempted_fb_idx) in attempted {
        if let Some(queue) = map.get_mut(country) {
            if let Some(fb_idx) = attempted_fb_idx {
                queue.untested.remove(fb_idx);
            }
            queue.untested.pop_front();
        }
    }

    tx_progress
        .send(format!(
            "STAGE 1: {}/{} COUNTRIES SUCCEEDED",
            succeeded_countries, total_countries
        ))
        .unwrap();
    Stage1Outcome {
        results,
        blocked_multi_country_parents,
        any_http_response,
    }
}

fn select_stage2_seeds(
    stage1_results: &[SpeedTestResult],
) -> (Vec<&'static Country>, Vec<&'static Country>) {
    let has_non_cdn = stage1_results
        .iter()
        .any(|r| r.item.country.is_some() && !r.is_cdn_edge);
    let mut by_speed: Vec<(usize, &'static Country)> = stage1_results
        .iter()
        .enumerate()
        .filter_map(|(idx, r)| {
            if has_non_cdn && r.is_cdn_edge {
                return None;
            }
            r.item.country.map(|c| (idx, c))
        })
        .collect();
    by_speed.sort_unstable_by(|&(ia, ca), &(ib, cb)| {
        stage1_results[ib]
            .speed
            .total_cmp(&stage1_results[ia].speed)
            .then_with(|| {
                stage1_results[ia]
                    .connection_time
                    .cmp(&stage1_results[ib].connection_time)
            })
            .then_with(|| ca.code.cmp(&cb.code))
    });

    let mut by_conn = by_speed.clone();
    by_conn.sort_unstable_by(|&(ia, ca), &(ib, cb)| {
        stage1_results[ia]
            .connection_time
            .cmp(&stage1_results[ib].connection_time)
            .then_with(|| {
                stage1_results[ib]
                    .speed
                    .total_cmp(&stage1_results[ia].speed)
            })
            .then_with(|| ca.code.cmp(&cb.code))
    });

    let union_top = |top_k: usize| -> Vec<&'static Country> {
        let mut seen: HashSet<CountryCode> = HashSet::new();
        let mut out: Vec<&'static Country> = Vec::with_capacity(top_k * 2);
        let mut speed_seen: HashSet<CountryCode> = HashSet::new();
        for &(_, c) in &by_speed {
            if speed_seen.len() >= top_k {
                break;
            }
            if speed_seen.insert(c.code) && seen.insert(c.code) {
                out.push(c);
            }
        }
        let mut conn_seen: HashSet<CountryCode> = HashSet::new();
        for &(_, c) in &by_conn {
            if conn_seen.len() >= top_k {
                break;
            }
            if conn_seen.insert(c.code) && seen.insert(c.code) {
                out.push(c);
            }
        }
        out
    };

    let seed_countries = union_top(STAGE2_SEED_TOP_K);
    let neighbor_origins = union_top(STAGE2_NEIGHBOR_ORIGIN_TOP_K);
    (seed_countries, neighbor_origins)
}

fn rate_country_link(map: &HashMap<&Country, CountryQueue>, link: &LinkTo) -> f64 {
    let Some(country) = Country::from_str(link.code.as_str()) else {
        return 0.0;
    };
    let mirrors_count = map.get(country).map_or(0, |q| q.total_mirrors);
    let mirrors_weight = (mirrors_count as f64).ln_1p();
    mirrors_weight / f64::from(link.distance)
}

pub fn test_speed_by_countries(
    mirrors: Vec<Mirror>,
    config: Arc<Config>,
    tx_progress: mpsc::Sender<String>,
    tx_results: mpsc::Sender<SpeedTestResults>,
) {
    let client = match speed_test_client() {
        Ok(client) => client,
        Err(e) => {
            tx_progress
                .send(format!("FAILED TO BUILD HTTP CLIENT: {}", e))
                .unwrap();
            return;
        }
    };

    test_speed_by_countries_with_client(mirrors, config, client, tx_progress, tx_results);
}

fn test_speed_by_countries_with_client(
    mirrors: Vec<Mirror>,
    config: Arc<Config>,
    client: reqwest::Client,
    tx_progress: mpsc::Sender<String>,
    tx_results: mpsc::Sender<SpeedTestResults>,
) {
    let (mut map, unlabeled_mirrors, labeled_mirrors_total, parent_country_counts) =
        prepare_country_queues(mirrors, &config);

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let semaphore = Arc::new(Semaphore::new(config.concurrency.max(1)));
    let active_countries = map.len();
    let required_results = config
        .top_mirrors_number_to_retest
        .max(config.max_mirrors_to_output.unwrap_or(0));

    // Stage 1: Global 1-per-country HTTP sweep with 2nd-mirror fallback.
    let Stage1Outcome {
        results: stage1_results,
        blocked_multi_country_parents,
        any_http_response: stage1_any_http_response,
    } = run_stage1_sweep(
        &mut map,
        &parent_country_counts,
        &client,
        &config,
        &runtime,
        &semaphore,
        &tx_progress,
    );

    // Stage 2: Deepening of top winning countries and close topology-linked neighbors.
    let (seed_countries, neighbor_origins) = select_stage2_seeds(&stage1_results);
    let mut stage2_mirrors: Vec<Mirror> = Vec::new();
    let mut deepened_codes: Vec<&str> = Vec::new();
    let mut neighbor_codes: Vec<&str> = Vec::new();

    if !seed_countries.is_empty() {
        let per_seed_floor = required_results.div_ceil(seed_countries.len().max(1));
        let deepen_per_country = config.country_test_mirrors_per_country.max(per_seed_floor);

        let mut selected_countries: HashSet<CountryCode> =
            seed_countries.iter().map(|c| c.code).collect();
        let mut seen_stage2_multi_country_parents: HashSet<String> = HashSet::new();

        for &country in &seed_countries {
            if let Some(queue) = map.get_mut(country) {
                let taken = take_stage2_mirrors(
                    &mut queue.untested,
                    deepen_per_country,
                    &parent_country_counts,
                    &blocked_multi_country_parents,
                    &mut seen_stage2_multi_country_parents,
                );
                if !taken.is_empty() {
                    deepened_codes.push(country.code.as_str());
                    stage2_mirrors.extend(taken);
                }
            }
        }

        for &origin in &neighbor_origins {
            let mut scored_links: Vec<(&'static Country, f64)> = origin
                .links
                .iter()
                .filter(|link| !selected_countries.contains(&link.code))
                .filter_map(|link| {
                    let neighbor = Country::from_str(link.code.as_str())?;
                    if !map.get(neighbor).is_some_and(|q| !q.untested.is_empty()) {
                        return None;
                    }
                    Some((neighbor, rate_country_link(&map, link)))
                })
                .collect();
            scored_links.sort_unstable_by(|a, b| {
                b.1.total_cmp(&a.1).then_with(|| a.0.code.cmp(&b.0.code))
            });

            let mut neighbors_added = 0;
            for (neighbor, _) in scored_links {
                if neighbors_added >= config.country_neighbors_per_country {
                    break;
                }
                if !selected_countries.insert(neighbor.code) {
                    continue;
                }
                if let Some(queue) = map.get_mut(neighbor) {
                    let taken = take_stage2_mirrors(
                        &mut queue.untested,
                        config.country_test_mirrors_per_country,
                        &parent_country_counts,
                        &blocked_multi_country_parents,
                        &mut seen_stage2_multi_country_parents,
                    );
                    if !taken.is_empty() {
                        neighbor_codes.push(neighbor.code.as_str());
                        stage2_mirrors.extend(taken);
                        neighbors_added += 1;
                    }
                }
            }
        }
    }

    let mut speed_test_results = stage1_results;
    let stage2_ran = !stage2_mirrors.is_empty();
    if stage2_ran {
        tx_progress.send(String::new()).unwrap();
        let stage2_msg = match (deepened_codes.is_empty(), neighbor_codes.is_empty()) {
            (false, true) => format!("STAGE 2: DEEPENING {}", deepened_codes.join(", ")),
            (false, false) => format!(
                "STAGE 2: DEEPENING {} + NEIGHBORS: {}",
                deepened_codes.join(", "),
                neighbor_codes.join(", ")
            ),
            (true, false) => format!("STAGE 2: NEIGHBORS: {}", neighbor_codes.join(", ")),
            (true, true) => unreachable!("stage2_mirrors is non-empty"),
        };
        tx_progress.send(stage2_msg).unwrap();

        let stage2_results = test_mirrors(
            stage2_mirrors,
            &client,
            &config,
            &runtime,
            Arc::clone(&semaphore),
            mpsc::Sender::clone(&tx_progress),
        );
        speed_test_results.extend(stage2_results);
    }
    speed_test_results.sort_by(|a, b| b.speed.total_cmp(&a.speed));

    // Low-yield fallback: test remaining untested labeled mirrors, unless > 8 countries
    // were probed in Stage 1 and every probe failed before receiving an HTTP response
    // (dead/offline network).
    let min_expected = cmp::min(labeled_mirrors_total, required_results.max(1));
    let stage1_dead_network = active_countries > STAGE2_SEED_TOP_K * 2
        && speed_test_results.is_empty()
        && !stage1_any_http_response;
    if speed_test_results.len() < min_expected && !stage1_dead_network {
        let mut countries: Vec<&'static Country> = map.keys().copied().collect();
        countries.sort_unstable_by_key(|c| c.code);
        let mut remaining_untested: Vec<Mirror> = Vec::new();
        for country in countries {
            if let Some(queue) = map.get_mut(country) {
                remaining_untested.extend(queue.untested.drain(..));
            }
        }
        if !remaining_untested.is_empty() {
            let fallback_stage = if stage2_ran { "STAGE 2" } else { "STAGE 1" };
            tx_progress
                .send(format!(
                    "{fallback_stage} YIELDED TOO FEW MIRRORS ({}), TESTING REMAINING LABELED MIRRORS",
                    speed_test_results.len()
                ))
                .unwrap();
            let fallback_results = test_mirrors(
                remaining_untested,
                &client,
                &config,
                &runtime,
                Arc::clone(&semaphore),
                mpsc::Sender::clone(&tx_progress),
            );
            speed_test_results.extend(fallback_results);
            speed_test_results.sort_by(|a, b| b.speed.total_cmp(&a.speed));
        }
    }

    if !unlabeled_mirrors.is_empty() {
        tx_progress.send(String::new()).unwrap();
        tx_progress
            .send("TESTING UNLABELED MIRRORS".to_string())
            .unwrap();

        let semaphore_for_unlabeled = Arc::new(Semaphore::new(
            config.concurrency_for_unlabeled.max(1),
        ));
        let results = test_mirrors(
            unlabeled_mirrors,
            &client,
            &config,
            &runtime,
            semaphore_for_unlabeled,
            mpsc::Sender::clone(&tx_progress),
        );

        speed_test_results.extend(results);
        speed_test_results.sort_by(|a, b| b.speed.total_cmp(&a.speed));
    }

    // Stage 3: Sequential re-test of top mirrors for accurate final ranking.
    tx_progress.send(String::new()).unwrap();
    if speed_test_results.is_empty() {
        tx_progress
            .send("NO RESULTS TO RE-TEST".to_string())
            .unwrap();
    } else {
        tx_progress
            .send("RE-TESTING TOP MIRRORS".to_string())
            .unwrap();

        let retest_semaphore = Arc::new(Semaphore::new(1));
        let mut other_results = speed_test_results.split_off(cmp::min(
            config.top_mirrors_number_to_retest,
            speed_test_results.len(),
        ));
        let top_mirrors = speed_test_results.into_iter().map(|result| result.item);

        let mut top_mirror_results = test_mirrors(
            top_mirrors,
            &client,
            &config,
            &runtime,
            retest_semaphore,
            mpsc::Sender::clone(&tx_progress),
        );
        top_mirror_results.append(&mut other_results);
        top_mirror_results.sort_by(|a, b| b.speed.total_cmp(&a.speed));
        tx_results.send(top_mirror_results).unwrap();
    }

    // Drop the shared HTTP client and channels before shutting down the runtime.
    // Without this runtime drop can block indefinitely (e.g. reqwest connection-pool cleanup)
    drop(client);
    drop(tx_progress);
    drop(tx_results);
    runtime.shutdown_timeout(Duration::from_secs(1));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Target;
    use crate::target_configs::stdin::StdinTarget;
    use std::io::{ErrorKind, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::{self, JoinHandle};
    use url::Url;

    fn test_config() -> Config {
        Config {
            target: Target::Stdin(StdinTarget {
                path_to_test: String::new(),
                path_to_return: String::new(),
                comment_prefix: "# ".to_string(),
                output_prefix: String::new(),
                separator: "\t".to_string(),
            }),
            protocols: Vec::new(),
            per_mirror_timeout: 2000,
            min_per_mirror: 10,
            max_per_mirror: 80,
            min_bytes_per_mirror: 1024,
            max_bytes_per_mirror: 10_000_000,
            eps: 0.0625,
            eps_checks: 40,
            concurrency: 8,
            concurrency_for_unlabeled: 8,
            max_jumps: 3,
            entry_country: "US".to_string(),
            exclude_countries: None,
            include_countries: None,
            country_neighbors_per_country: 3,
            country_test_mirrors_per_country: 3,
            top_mirrors_number_to_retest: 5,
            max_mirrors_to_output: None,
            save_to_file: None,
            allow_root: false,
            disable_comments: false,
            disable_comments_in_file: false,
            disable_untested_fallback: false,
            excluded_countries_set: HashSet::new(),
            included_countries_set: HashSet::new(),
        }
    }

    fn make_mirror(url: &str, country_code: Option<&str>) -> Mirror {
        let parsed = Url::parse(url).unwrap();
        Mirror {
            url: parsed.clone(),
            url_to_test: parsed,
            country: country_code.map(|cc| Country::from_str(cc).unwrap()),
        }
    }

    enum RouteResponse {
        Fixed {
            status: u16,
            body: Vec<u8>,
            keep_alive: bool,
            chunk_delay: Option<Duration>,
        },
        Truncated {
            declared_len: usize,
            body: Vec<u8>,
        },
        BurstThenStall {
            declared_len: usize,
            burst: Vec<u8>,
            stall: Duration,
        },
        ChunkedBurstThenStallEof {
            burst: Vec<u8>,
            stall_before_eof: Duration,
        },
        CloseWithoutResponse,
        Chunked {
            chunk_size: usize,
            chunks: usize,
            delay: Duration,
            header_delay: Duration,
        },
        RangeAware {
            body: Vec<u8>,
        },
        WithHeaders {
            headers: Vec<(&'static str, &'static str)>,
            inner: Box<RouteResponse>,
        },
    }

    struct InFlightGuard {
        counter: Arc<AtomicUsize>,
    }

    impl InFlightGuard {
        fn enter(counter: &Arc<AtomicUsize>, peak: &AtomicUsize) -> Self {
            let cur = counter.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(cur, Ordering::SeqCst);
            Self {
                counter: Arc::clone(counter),
            }
        }
    }

    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            self.counter.fetch_sub(1, Ordering::SeqCst);
        }
    }

    type RangeHeaderLog = Vec<(String, Option<String>)>;

    struct ServerStats {
        connections: usize,
        max_requests_per_connection: usize,
        max_in_flight: usize,
        max_retest_in_flight: usize,
        hits: HashMap<String, usize>,
        request_log: Vec<String>,
        range_headers: RangeHeaderLog,
    }

    struct LocalHttpServer {
        addr: SocketAddr,
        base_url: String,
        stop: Arc<AtomicBool>,
        connections: Arc<AtomicUsize>,
        max_requests_per_connection: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        max_retest_in_flight: Arc<AtomicUsize>,
        hits: Arc<Mutex<HashMap<String, usize>>>,
        request_log: Arc<Mutex<Vec<String>>>,
        range_headers: Arc<Mutex<RangeHeaderLog>>,
        handle: JoinHandle<()>,
    }

    impl LocalHttpServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str) -> RouteResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let base_url = format!("http://{addr}");
            let stop = Arc::new(AtomicBool::new(false));
            let connections = Arc::new(AtomicUsize::new(0));
            let max_requests_per_connection = Arc::new(AtomicUsize::new(0));
            let in_flight = Arc::new(AtomicUsize::new(0));
            let max_in_flight = Arc::new(AtomicUsize::new(0));
            let retest_in_flight = Arc::new(AtomicUsize::new(0));
            let max_retest_in_flight = Arc::new(AtomicUsize::new(0));
            let hits = Arc::new(Mutex::new(HashMap::new()));
            let request_log = Arc::new(Mutex::new(Vec::new()));
            let range_headers = Arc::new(Mutex::new(Vec::new()));
            let handler = Arc::new(handler);

            let stop_flag = Arc::clone(&stop);
            let conn_counter = Arc::clone(&connections);
            let max_reqs_counter = Arc::clone(&max_requests_per_connection);
            let max_in_flight_counter = Arc::clone(&max_in_flight);
            let max_retest_in_flight_counter = Arc::clone(&max_retest_in_flight);
            let hit_map = Arc::clone(&hits);
            let req_log = Arc::clone(&request_log);
            let range_log = Arc::clone(&range_headers);

            let handle = thread::spawn(move || {
                let mut workers = Vec::new();
                while !stop_flag.load(Ordering::SeqCst) {
                    let stream = match listener.accept() {
                        Ok((stream, _)) => stream,
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        Err(err) => panic!("accept failed: {err}"),
                    };
                    conn_counter.fetch_add(1, Ordering::SeqCst);
                    let worker_stop = Arc::clone(&stop_flag);
                    let worker_max_reqs = Arc::clone(&max_reqs_counter);
                    let worker_in_flight = Arc::clone(&in_flight);
                    let worker_max_in_flight = Arc::clone(&max_in_flight_counter);
                    let worker_retest_in_flight = Arc::clone(&retest_in_flight);
                    let worker_max_retest_in_flight = Arc::clone(&max_retest_in_flight_counter);
                    let worker_hits = Arc::clone(&hit_map);
                    let worker_req_log = Arc::clone(&req_log);
                    let worker_range_log = Arc::clone(&range_log);
                    let worker_handler = Arc::clone(&handler);
                    workers.push(thread::spawn(move || {
                        handle_connection(
                            stream,
                            worker_stop,
                            worker_max_reqs,
                            worker_in_flight,
                            worker_max_in_flight,
                            worker_retest_in_flight,
                            worker_max_retest_in_flight,
                            worker_hits,
                            worker_req_log,
                            worker_range_log,
                            worker_handler,
                        );
                    }));
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            Self {
                addr,
                base_url,
                stop,
                connections,
                max_requests_per_connection,
                max_in_flight,
                max_retest_in_flight,
                hits,
                request_log,
                range_headers,
                handle,
            }
        }

        fn addr(&self) -> SocketAddr {
            self.addr
        }

        fn url(&self, path: &str) -> String {
            format!("{}{}", self.base_url, path)
        }

        fn stop(self) -> ServerStats {
            self.stop.store(true, Ordering::SeqCst);
            self.handle.join().unwrap();
            ServerStats {
                connections: self.connections.load(Ordering::SeqCst),
                max_requests_per_connection: self.max_requests_per_connection.load(Ordering::SeqCst),
                max_in_flight: self.max_in_flight.load(Ordering::SeqCst),
                max_retest_in_flight: self.max_retest_in_flight.load(Ordering::SeqCst),
                hits: self.hits.lock().unwrap().clone(),
                request_log: self.request_log.lock().unwrap().clone(),
                range_headers: self.range_headers.lock().unwrap().clone(),
            }
        }
    }

    fn read_http_request(
        stream: &mut TcpStream,
        stop: &AtomicBool,
    ) -> Option<(String, Option<String>)> {
        let mut request = Vec::new();
        let mut buf = [0_u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            match stream.read(&mut buf) {
                Ok(0) => return None,
                Ok(n) => request.extend_from_slice(&buf[..n]),
                Err(err)
                    if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
                {
                    if stop.load(Ordering::SeqCst) {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
        let header_str = std::str::from_utf8(&request).ok()?;
        let mut lines = header_str.lines();
        let first_line = lines.next()?;
        let path = first_line.split_whitespace().nth(1)?;
        let range = lines.find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("range")
                .then(|| value.trim().to_string())
        });
        Some((path.to_string(), range))
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_connection<F>(
        mut stream: TcpStream,
        stop: Arc<AtomicBool>,
        max_reqs_per_conn: Arc<AtomicUsize>,
        in_flight: Arc<AtomicUsize>,
        max_in_flight: Arc<AtomicUsize>,
        retest_in_flight: Arc<AtomicUsize>,
        max_retest_in_flight: Arc<AtomicUsize>,
        hits: Arc<Mutex<HashMap<String, usize>>>,
        request_log: Arc<Mutex<Vec<String>>>,
        range_headers: Arc<Mutex<RangeHeaderLog>>,
        handler: Arc<F>,
    ) where
        F: Fn(&str) -> RouteResponse + Send + Sync,
    {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));

        let mut reqs_on_conn: usize = 0;
        while !stop.load(Ordering::SeqCst) {
            let Some((path, range_header)) = read_http_request(&mut stream, &stop) else {
                break;
            };
            reqs_on_conn += 1;
            max_reqs_per_conn.fetch_max(reqs_on_conn, Ordering::SeqCst);
            request_log.lock().unwrap().push(path.clone());
            range_headers
                .lock()
                .unwrap()
                .push((path.clone(), range_header.clone()));
            let hit_count = {
                let mut map = hits.lock().unwrap();
                let entry = map.entry(path.clone()).or_insert(0);
                *entry += 1;
                *entry
            };
            let mut in_flight_guard = Some(InFlightGuard::enter(&in_flight, &max_in_flight));
            let mut retest_guard = (hit_count >= 2)
                .then(|| InFlightGuard::enter(&retest_in_flight, &max_retest_in_flight));

            let mut extra_headers = String::new();
            let mut route = handler(&path);
            while let RouteResponse::WithHeaders { headers, inner } = route {
                for (name, value) in headers {
                    extra_headers.push_str(&format!("{name}: {value}\r\n"));
                }
                route = *inner;
            }

            match route {
                RouteResponse::Fixed {
                    status,
                    body,
                    keep_alive,
                    chunk_delay,
                } => {
                    let conn_header = if keep_alive { "keep-alive" } else { "close" };
                    let header = if status == 204 {
                        format!(
                            "HTTP/1.1 204 No Content\r\n{extra_headers}Connection: {conn_header}\r\n\r\n"
                        )
                    } else {
                        format!(
                            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\n{extra_headers}Connection: {conn_header}\r\n\r\n",
                            body.len()
                        )
                    };
                    let delayed_2xx_body = (200..300).contains(&status)
                        && status != 204
                        && !body.is_empty()
                        && chunk_delay.is_some();
                    if !delayed_2xx_body {
                        in_flight_guard.take();
                        retest_guard.take();
                    }
                    if stream.write_all(header.as_bytes()).is_err() {
                        break;
                    }
                    if status != 204 && !body.is_empty() {
                        if let Some(delay) = chunk_delay {
                            let mid = body.len() / 2;
                            if stream.write_all(&body[..mid]).is_err() || stream.flush().is_err() {
                                break;
                            }
                            thread::sleep(delay);
                            if delayed_2xx_body {
                                in_flight_guard.take();
                                retest_guard.take();
                            }
                            if stream.write_all(&body[mid..]).is_err() {
                                break;
                            }
                        } else if stream.write_all(&body).is_err() {
                            break;
                        }
                    }
                    if stream.flush().is_err() || !keep_alive {
                        break;
                    }
                }
                RouteResponse::Truncated { declared_len, body } => {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(header.as_bytes());
                    in_flight_guard.take();
                    retest_guard.take();
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                    break;
                }
                RouteResponse::BurstThenStall {
                    declared_len,
                    burst,
                    stall,
                } => {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
                    );
                    if stream.write_all(header.as_bytes()).is_err()
                        || stream.write_all(&burst).is_err()
                        || stream.flush().is_err()
                    {
                        break;
                    }
                    let deadline = Instant::now() + stall;
                    while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(5));
                    }
                    break;
                }
                RouteResponse::ChunkedBurstThenStallEof {
                    burst,
                    stall_before_eof,
                } => {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n{extra_headers}Connection: close\r\n\r\n"
                    );
                    let chunk_header = format!("{:x}\r\n", burst.len());
                    if stream.write_all(header.as_bytes()).is_err()
                        || stream.write_all(chunk_header.as_bytes()).is_err()
                        || stream.write_all(&burst).is_err()
                        || stream.write_all(b"\r\n").is_err()
                        || stream.flush().is_err()
                    {
                        break;
                    }
                    let deadline = Instant::now() + stall_before_eof;
                    while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                        let rem = deadline.saturating_duration_since(Instant::now());
                        thread::sleep(rem.min(Duration::from_millis(5)));
                    }
                    if !stop.load(Ordering::SeqCst) {
                        let _ = stream.write_all(b"0\r\n\r\n");
                        let _ = stream.flush();
                    }
                    break;
                }
                RouteResponse::CloseWithoutResponse => {
                    in_flight_guard.take();
                    retest_guard.take();
                    break;
                }
                RouteResponse::Chunked {
                    chunk_size,
                    chunks,
                    delay,
                    header_delay,
                } => {
                    if !header_delay.is_zero() {
                        let deadline = Instant::now() + header_delay;
                        while Instant::now() < deadline && !stop.load(Ordering::SeqCst) {
                            let rem = deadline.saturating_duration_since(Instant::now());
                            thread::sleep(rem.min(Duration::from_millis(5)));
                        }
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    let total = chunk_size * chunks;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\n{extra_headers}Connection: close\r\n\r\n"
                    );
                    if chunks == 0 {
                        in_flight_guard.take();
                        retest_guard.take();
                    }
                    if stream.write_all(header.as_bytes()).is_err() {
                        break;
                    }
                    let chunk = vec![b'a'; chunk_size];
                    for i in 0..chunks {
                        if stop.load(Ordering::SeqCst) {
                            break;
                        }
                        if i + 1 == chunks {
                            in_flight_guard.take();
                            retest_guard.take();
                        }
                        if stream.write_all(&chunk).is_err() || stream.flush().is_err() {
                            break;
                        }
                        if i + 1 < chunks && !delay.is_zero() {
                            thread::sleep(delay);
                        }
                    }
                    break;
                }
                RouteResponse::RangeAware { body } => {
                    in_flight_guard.take();
                    retest_guard.take();
                    if let Some(range) = range_header.as_deref() {
                        if let Some(end) = range
                            .strip_prefix("bytes=0-")
                            .and_then(|s| s.parse::<usize>().ok())
                        {
                            if body.is_empty() {
                                let header = format!(
                                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */0\r\nContent-Length: 0\r\n{extra_headers}Connection: close\r\n\r\n"
                                );
                                let _ = stream.write_all(header.as_bytes());
                            } else {
                                let actual_end = end.min(body.len() - 1);
                                let slice = &body[..=actual_end];
                                let header = format!(
                                    "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{actual_end}/{}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
                                    body.len(),
                                    slice.len()
                                );
                                if stream.write_all(header.as_bytes()).is_ok() {
                                    let _ = stream.write_all(slice);
                                }
                            }
                            let _ = stream.flush();
                            break;
                        }
                    }
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
                        body.len()
                    );
                    if stream.write_all(header.as_bytes()).is_ok() {
                        let _ = stream.write_all(&body);
                    }
                    let _ = stream.flush();
                    break;
                }
                RouteResponse::WithHeaders { .. } => unreachable!("unwrapped above"),
            }
        }
    }

    #[test]
    fn rejects_non_2xx_even_with_large_body() {
        let server = LocalHttpServer::start(|path| {
            let status = match path {
                "/404" => 404,
                "/503" => 503,
                _ => 500,
            };
            RouteResponse::Fixed {
                status,
                body: vec![b'x'; 80_000],
                keep_alive: false,
                chunk_delay: None,
            }
        });

        let mut cfg = test_config();
        cfg.min_bytes_per_mirror = 70_000;
        let cfg = Arc::new(cfg);
        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(4));

        for (path, expected_status) in [("/404", 404_u16), ("/503", 503_u16)] {
            let (tx, rx) = mpsc::channel();
            let mirror = make_mirror(&server.url(path), Some("US"));
            let res = runtime.block_on(test_single_mirror(
                mirror,
                client.clone(),
                Arc::clone(&cfg),
                Arc::clone(&semaphore),
                tx,
            ));
            assert!(
                matches!(res, Err(SpeedTestError::HttpStatusError(code)) if code == expected_status),
                "expected HttpStatusError({expected_status}), got {res:?}"
            );
            let logs: Vec<String> = rx.try_iter().collect();
            assert!(
                logs.iter()
                    .any(|l| l.contains(&format!("[US] FAILED TO FETCH (HTTP {expected_status})"))),
                "expected HTTP {expected_status} log, got {logs:?}"
            );
        }

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        server.stop();
    }

    #[test]
    fn rejects_empty_2xx_without_nan_panic() {
        let server = LocalHttpServer::start(|path| {
            let status = if path == "/204" { 204 } else { 200 };
            RouteResponse::Fixed {
                status,
                body: Vec::new(),
                keep_alive: false,
                chunk_delay: None,
            }
        });

        let mut cfg = test_config();
        cfg.min_bytes_per_mirror = 0;
        let cfg = Arc::new(cfg);
        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(4));

        for path in ["/204", "/empty-200"] {
            let (tx, rx) = mpsc::channel();
            let mirror = make_mirror(&server.url(path), Some("US"));
            let res = runtime.block_on(test_single_mirror(
                mirror,
                client.clone(),
                Arc::clone(&cfg),
                Arc::clone(&semaphore),
                tx,
            ));
            assert!(
                matches!(res, Err(SpeedTestError::TooFewBytesDownloadedError)),
                "expected TooFewBytesDownloadedError for {path}, got {res:?}"
            );
            let logs: Vec<String> = rx.try_iter().collect();
            assert!(
                logs.iter()
                    .any(|l| l.starts_with("[US] TOO FEW BYTES LOADED ")),
                "expected [US] TOO FEW BYTES LOADED log for {path}, got {logs:?}"
            );
        }

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        server.stop();
    }

    #[test]
    fn rejects_truncated_200_body() {
        let server = LocalHttpServer::start(|_| RouteResponse::Truncated {
            declared_len: 200_000,
            body: vec![b'x'; 80_000],
        });

        let mut cfg = test_config();
        cfg.min_bytes_per_mirror = 70_000;
        cfg.min_per_mirror = 1;
        cfg.max_per_mirror = 1000;
        cfg.eps_checks = 40;
        let cfg = Arc::new(cfg);
        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(4));

        let (tx, rx) = mpsc::channel();
        let mirror = make_mirror(&server.url("/truncated"), Some("US"));
        let res = runtime.block_on(test_single_mirror(
            mirror,
            client.clone(),
            cfg,
            semaphore,
            tx,
        ));
        assert!(
            matches!(res, Err(SpeedTestError::DownloadError(_))),
            "expected DownloadError on truncated 200 body, got {res:?}"
        );
        let logs: Vec<String> = rx.try_iter().collect();
        assert!(
            logs.iter().any(|l| l.contains("[US] FAILED TO DOWNLOAD")),
            "expected FAILED TO DOWNLOAD log, got {logs:?}"
        );

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        server.stop();
    }

    #[test]
    fn stall_timeout_counts_stall_duration_and_eps_checks_zero_does_not_panic() {
        // 1. Burst 80 KB immediately then stall past max_per_mirror (150ms):
        // elapsed must reflect the stall window rather than the 1-2ms burst.
        let stall_server = LocalHttpServer::start(|_| RouteResponse::BurstThenStall {
            declared_len: 500_000,
            burst: vec![b'x'; 80_000],
            stall: Duration::from_secs(2),
        });

        let mut cfg = test_config();
        cfg.min_bytes_per_mirror = 70_000;
        cfg.min_per_mirror = 20;
        cfg.max_per_mirror = 150;
        cfg.eps_checks = 40;
        let cfg = Arc::new(cfg);
        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(2));

        let (tx, _rx) = mpsc::channel();
        let res = runtime
            .block_on(test_single_mirror(
                make_mirror(&stall_server.url("/stall"), Some("US")),
                client.clone(),
                cfg,
                Arc::clone(&semaphore),
                tx,
            ))
            .expect("burst-then-stall above min_bytes should produce a timed-out sample");
        assert!(
            res.elapsed >= Duration::from_millis(120),
            "expected elapsed to include stall window (~150ms), got {:?}",
            res.elapsed
        );
        assert!(
            res.speed < 1_000_000.0,
            "expected speed to reflect ~80KB/150ms (~533KB/s), not burst speed, got {:.1} B/s",
            res.speed
        );
        stall_server.stop();

        // 2. eps_checks = 0 disables stability early-stop cleanly without dividing by zero.
        let chunk_server = LocalHttpServer::start(|_| RouteResponse::Chunked {
            chunk_size: 4096,
            chunks: 4,
            delay: Duration::from_millis(5),
            header_delay: Duration::ZERO,
        });
        let mut zero_eps_cfg = test_config();
        zero_eps_cfg.eps_checks = 0;
        zero_eps_cfg.min_bytes_per_mirror = 1024;
        zero_eps_cfg.min_per_mirror = 10;
        zero_eps_cfg.max_per_mirror = 200;
        let zero_eps_cfg = Arc::new(zero_eps_cfg);

        let (tx, _rx) = mpsc::channel();
        let res = runtime
            .block_on(test_single_mirror(
                make_mirror(&chunk_server.url("/ok"), Some("DE")),
                client.clone(),
                zero_eps_cfg,
                semaphore,
                tx,
            ))
            .expect("eps_checks = 0 must succeed cleanly without panicking");
        assert!(res.speed.is_finite() && res.speed > 0.0);

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        chunk_server.stop();
    }

    #[test]
    fn chunked_stall_before_eof_counts_wait_time_consistently_with_timeout() {
        // Two chunked responses send the same 80 KB payload immediately and then stall before
        // sending the terminating 0-byte chunk: one finishes cleanly before max_per_mirror (200ms),
        // the other times out at max_per_mirror. Both must count the stall wait in elapsed/speed.
        let server = LocalHttpServer::start(|path| match path {
            "/stall-eof" => RouteResponse::ChunkedBurstThenStallEof {
                burst: vec![b'x'; 80_000],
                stall_before_eof: Duration::from_millis(140),
            },
            "/stall-timeout" => RouteResponse::ChunkedBurstThenStallEof {
                burst: vec![b'x'; 80_000],
                stall_before_eof: Duration::from_millis(500),
            },
            other => panic!("unexpected path {other}"),
        });

        let mut cfg = test_config();
        cfg.min_bytes_per_mirror = 70_000;
        cfg.min_per_mirror = 20;
        cfg.max_per_mirror = 200;
        cfg.eps_checks = 40;
        let cfg = Arc::new(cfg);
        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(2));

        let (tx_eof, _rx_eof) = mpsc::channel();
        let eof_res = runtime
            .block_on(test_single_mirror(
                make_mirror(&server.url("/stall-eof"), Some("US")),
                client.clone(),
                Arc::clone(&cfg),
                Arc::clone(&semaphore),
                tx_eof,
            ))
            .expect("chunked stall-before-EOF should succeed");

        let (tx_timeout, _rx_timeout) = mpsc::channel();
        let timeout_res = runtime
            .block_on(test_single_mirror(
                make_mirror(&server.url("/stall-timeout"), Some("US")),
                client.clone(),
                cfg,
                semaphore,
                tx_timeout,
            ))
            .expect("chunked stall-past-deadline should succeed on buffered burst");

        assert!(
            eof_res.elapsed >= Duration::from_millis(120),
            "clean EOF must include pre-EOF stall duration (~140ms), got {:?}",
            eof_res.elapsed
        );
        assert!(
            eof_res.speed < 1_000_000.0,
            "clean EOF speed must reflect ~80KB/140ms (~571KB/s), not burst speed, got {:.1} B/s",
            eof_res.speed
        );
        assert!(
            timeout_res.elapsed >= Duration::from_millis(170),
            "timed-out stall must include max_per_mirror wait (~200ms), got {:?}",
            timeout_res.elapsed
        );
        assert!(
            timeout_res.speed < 1_000_000.0,
            "timed-out speed must reflect ~80KB/200ms (~400KB/s), got {:.1} B/s",
            timeout_res.speed
        );
        let speed_ratio = eof_res.speed / timeout_res.speed;
        assert!(
            speed_ratio < 2.5,
            "clean EOF and timeout speeds should track elapsed ratio (~1.4x), not diverge: eof={:.1} B/s ({:?}), timeout={:.1} B/s ({:?})",
            eof_res.speed,
            eof_res.elapsed,
            timeout_res.speed,
            timeout_res.elapsed
        );

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        server.stop();
    }

    #[test]
    fn per_mirror_timeout_bounds_connect_separately_from_download_window() {
        let server = LocalHttpServer::start(|path| match path {
            // Case (a): 110ms header delay + ~140ms body (5 x 4 KiB = 20 KiB, 4 x 35ms delays)
            // = ~250ms total > 180ms per_mirror_timeout, while each phase stays inside its own cap.
            "/slow-handshake" => RouteResponse::Chunked {
                chunk_size: 4096,
                chunks: 5,
                delay: Duration::from_millis(35),
                header_delay: Duration::from_millis(110),
            },
            // Case (b): 300ms header delay exceeds 80ms per_mirror_timeout.
            "/connect-timeout" => RouteResponse::Chunked {
                chunk_size: 4096,
                chunks: 2,
                delay: Duration::from_millis(5),
                header_delay: Duration::from_millis(300),
            },
            _ => unreachable!(),
        });

        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(2));

        // Case (a): slow handshake + full 20 KiB download exceeding per_mirror_timeout combined succeeds.
        let mut cfg = test_config();
        cfg.per_mirror_timeout = 180;
        cfg.min_per_mirror = 30;
        cfg.max_per_mirror = 250;
        cfg.min_bytes_per_mirror = 20_480;
        cfg.eps_checks = 40;
        let ok_cfg = Arc::new(cfg);

        let (tx, _rx) = mpsc::channel();
        let res = runtime
            .block_on(test_single_mirror(
                make_mirror(&server.url("/slow-handshake"), Some("US")),
                client.clone(),
                ok_cfg,
                Arc::clone(&semaphore),
                tx,
            ))
            .expect("connected mirror must get its full download window even when total time exceeds per_mirror_timeout");
        assert!(
            res.connection_time >= Duration::from_millis(90),
            "expected connection_time >= 90ms, got {:?}",
            res.connection_time
        );
        assert!(
            res.elapsed >= Duration::from_millis(100) && res.elapsed < Duration::from_millis(250),
            "expected full body download window between 100ms and 250ms, got {:?}",
            res.elapsed
        );
        assert!(
            res.connection_time + res.elapsed > Duration::from_millis(180),
            "expected combined connect+download ({:?}) to exceed per_mirror_timeout (180ms)",
            res.connection_time + res.elapsed
        );
        assert!(res.speed.is_finite() && res.speed > 0.0);

        // Case (b): header latency exceeding per_mirror_timeout fails promptly with ConnectTimeoutError.
        let mut timeout_cfg = test_config();
        timeout_cfg.per_mirror_timeout = 80;
        timeout_cfg.min_per_mirror = 30;
        timeout_cfg.max_per_mirror = 250;
        timeout_cfg.min_bytes_per_mirror = 20_480;
        timeout_cfg.eps_checks = 40;
        let timeout_cfg = Arc::new(timeout_cfg);
        let (tx, rx) = mpsc::channel();
        let started = Instant::now();
        let err = runtime.block_on(test_single_mirror(
            make_mirror(&server.url("/connect-timeout"), Some("US")),
            client.clone(),
            timeout_cfg,
            semaphore,
            tx,
        ));
        let wall = started.elapsed();
        assert!(
            matches!(err, Err(SpeedTestError::ConnectTimeoutError)),
            "expected ConnectTimeoutError, got {err:?}"
        );
        assert!(
            wall < Duration::from_millis(250),
            "expected connect timeout to abort well before 300ms header_delay, took {:?}",
            wall
        );
        let logs: Vec<String> = rx.try_iter().collect();
        assert!(
            logs.iter()
                .any(|l| l.starts_with("[US] FAILED TO CONNECT TO ")),
            "expected FAILED TO CONNECT TO log, got {logs:?}"
        );

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        server.stop();
    }

    #[test]
    fn shared_client_disables_idle_pooling() {
        let make_server = || {
            LocalHttpServer::start(|_| RouteResponse::Fixed {
                status: 200,
                body: vec![b'a'; 8192],
                keep_alive: true,
                chunk_delay: Some(Duration::from_millis(2)),
            })
        };

        let mut cfg = test_config();
        cfg.min_bytes_per_mirror = 1024;
        cfg.min_per_mirror = 1;
        cfg.max_per_mirror = 1000;
        cfg.eps_checks = 40;
        let cfg = Arc::new(cfg);
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(1));

        // Control: default pooled reqwest::Client reuses 1 TCP connection across 2 requests.
        let control_server = make_server();
        let pooled_client = reqwest::Client::new();
        runtime.block_on(async {
            for i in 0..2 {
                let (tx, _rx) = mpsc::channel();
                let mirror = make_mirror(&control_server.url("/ok"), Some("US"));
                let res = test_single_mirror(
                    mirror,
                    pooled_client.clone(),
                    Arc::clone(&cfg),
                    Arc::clone(&semaphore),
                    tx,
                )
                .await;
                assert!(res.is_ok(), "control request failed: {res:?}");
                if i == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        });
        drop(pooled_client);
        let control_stats = control_server.stop();
        assert_eq!(control_stats.hits.get("/ok").copied(), Some(2));
        assert_eq!(
            control_stats.connections, 1,
            "pooled control client should reuse 1 TCP connection"
        );
        assert_eq!(
            control_stats.max_requests_per_connection, 2,
            "pooled control client should serve both requests on 1 TCP connection"
        );

        // Shared speed_test_client opens 2 distinct TCP connections across 2 requests.
        let test_server = make_server();
        let unpooled_client = speed_test_client().unwrap();
        runtime.block_on(async {
            for i in 0..2 {
                let (tx, _rx) = mpsc::channel();
                let mirror = make_mirror(&test_server.url("/ok"), Some("US"));
                let res = test_single_mirror(
                    mirror,
                    unpooled_client.clone(),
                    Arc::clone(&cfg),
                    Arc::clone(&semaphore),
                    tx,
                )
                .await;
                assert!(res.is_ok(), "speed_test_client request failed: {res:?}");
                if i == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        });
        drop(unpooled_client);
        let test_stats = test_server.stop();
        assert_eq!(test_stats.hits.get("/ok").copied(), Some(2));
        assert_eq!(
            test_stats.connections, 2,
            "speed_test_client must disable idle pooling and open 2 distinct TCP connections"
        );
        assert_eq!(
            test_stats.max_requests_per_connection, 1,
            "speed_test_client must not reuse TCP connections"
        );

        runtime.shutdown_timeout(Duration::from_secs(1));
    }

    #[test]
    fn rate_country_link_distance_first() {
        let make_queue = |n: usize| CountryQueue {
            total_mirrors: n,
            untested: (0..n)
                .map(|i| make_mirror(&format!("http://example.org/{i}"), None))
                .collect(),
        };

        // Zero mirrors always scores 0.0.
        let empty_map: HashMap<&Country, CountryQueue> = HashMap::new();
        let de = Country::from_str("DE").unwrap();
        let nl_link = de
            .links
            .iter()
            .find(|l| l.code == "NL")
            .expect("DE -> NL link should exist");
        let in_link = de
            .links
            .iter()
            .find(|l| l.code == "IN")
            .expect("DE -> IN link should exist");

        assert_eq!(rate_country_link(&empty_map, nl_link), 0.0);

        // DistanceFirst: close neighbor with 2 mirrors beats far country with 120 mirrors:
        // DE -> NL (2) vs DE -> IN (120).
        let mut mixed_map: HashMap<&Country, CountryQueue> = HashMap::new();
        mixed_map.insert(Country::from_str("NL").unwrap(), make_queue(2));
        mixed_map.insert(Country::from_str("IN").unwrap(), make_queue(120));
        let nl_score = rate_country_link(&mixed_map, nl_link);
        let in_score = rate_country_link(&mixed_map, in_link);
        assert!(
            nl_score > in_score,
            "expected DE -> NL (2 mirrors: {nl_score}) > DE -> IN (120 mirrors: {in_score})"
        );

        // Scoring uses `total_mirrors`, so BE vs AT from DE does not flip after Stage 1 pops.
        let be_link = de
            .links
            .iter()
            .find(|l| l.code == "BE")
            .expect("DE -> BE link should exist");
        let at_link = de
            .links
            .iter()
            .find(|l| l.code == "AT")
            .expect("DE -> AT link should exist");
        let be = Country::from_str("BE").unwrap();
        let at = Country::from_str("AT").unwrap();
        let mut pop_map: HashMap<&Country, CountryQueue> = HashMap::new();
        pop_map.insert(be, make_queue(3));
        pop_map.insert(at, make_queue(6));

        let be_before = rate_country_link(&pop_map, be_link);
        let at_before = rate_country_link(&pop_map, at_link);
        assert!(
            be_before > at_before,
            "expected DE -> BE (3 mirrors: {be_before}) > DE -> AT (6 mirrors: {at_before})"
        );

        // Pop 2 from BE (leaving 1 untested) and 1 from AT (leaving 5 untested):
        // scoring by `untested.len()` would flip AT > BE, but `total_mirrors` stays identical.
        pop_map.get_mut(be).unwrap().untested.drain(..2);
        pop_map.get_mut(at).unwrap().untested.drain(..1);
        assert_eq!(pop_map[be].untested.len(), 1);
        assert_eq!(pop_map[at].untested.len(), 5);
        assert_eq!(rate_country_link(&pop_map, be_link), be_before);
        assert_eq!(rate_country_link(&pop_map, at_link), at_before);
        assert!(rate_country_link(&pop_map, be_link) > rate_country_link(&pop_map, at_link));
    }

    #[test]
    fn prepare_country_queues_sorts_by_parent_domain_count_and_take_stage2_defers_preserving_order()
    {
        let mut mirrors: Vec<Mirror> = Vec::new();
        let mut add = |cc: Option<&str>, urls: &[&str]| {
            mirrors.extend(urls.iter().map(|u| make_mirror(u, cc)));
        };

        add(
            Some("KR"),
            &[
                "https://kr.mirrors.cicku.me/arch/",
                "https://kr.arch.niranjan.co/arch/",
                "https://ftp.kaist.ac.kr/ArchLinux/",
                "https://mirror.navercorp.com/archlinux/",
            ],
        );
        // JP shares mirrors.cicku.me (count=2) while arch.niranjan.co appears only in KR (+ excluded FR -> count=1).
        add(
            Some("JP"),
            &[
                "https://jp.mirrors.cicku.me/arch/",
                "https://ftp.jaist.ac.jp/pub/Linux/ArchLinux/",
            ],
        );
        add(
            Some("US"),
            &[
                "http://Mirror.Example/p1",
                "http://mirror.example/p2",
                "https://mirror.example/p3",
                "http://mirror.example/p4",
            ],
        );
        // FR: excluded -> omitted from queues, excluded from parent_country_counts and labeled_mirrors_total.
        add(
            Some("FR"),
            &[
                "https://fr.mirrors.cicku.me/arch/",
                "https://fr.arch.niranjan.co/arch/",
            ],
        );
        add(None, &["https://unlabeled.example/arch/"]);

        let mut cfg = test_config();
        cfg.excluded_countries_set.insert("fr".to_string());

        let (mut map, unlabeled, labeled_total, counts) = prepare_country_queues(mirrors, &cfg);
        assert_eq!(unlabeled.len(), 1);
        assert_eq!(unlabeled[0].url.as_str(), "https://unlabeled.example/arch/");
        assert!(!map.contains_key(Country::from_str("FR").unwrap()));
        assert_eq!(labeled_total, 10);
        assert_eq!(counts.get("mirrors.cicku.me").copied(), Some(2));
        assert_eq!(counts.get("arch.niranjan.co").copied(), Some(1));

        let urls_for = |map: &HashMap<&Country, CountryQueue>, cc: &str| -> Vec<String> {
            map[Country::from_str(cc).unwrap()]
                .untested
                .iter()
                .map(|m| m.url.as_str().to_string())
                .collect()
        };

        // Single-country mirrors stay in exact upstream order ahead of multi-country cicku.me.
        assert_eq!(
            urls_for(&map, "KR"),
            vec![
                "https://kr.arch.niranjan.co/arch/",
                "https://ftp.kaist.ac.kr/ArchLinux/",
                "https://mirror.navercorp.com/archlinux/",
                "https://kr.mirrors.cicku.me/arch/",
            ]
        );
        assert_eq!(
            urls_for(&map, "US"),
            vec![
                "http://mirror.example/p1",
                "http://mirror.example/p2",
                "https://mirror.example/p3",
                "http://mirror.example/p4",
            ]
        );

        // Verify total_mirrors preservation and early-stop draining via take_stage2_mirrors.
        let us = Country::from_str("US").unwrap();
        let us_q = map.get_mut(us).unwrap();
        let blocked = HashSet::new();
        let mut seen = HashSet::new();
        assert_eq!(us_q.total_mirrors, 4);
        assert!(
            take_stage2_mirrors(&mut us_q.untested, 0, &counts, &blocked, &mut seen).is_empty()
        );
        let first_two: Vec<String> =
            take_stage2_mirrors(&mut us_q.untested, 2, &counts, &blocked, &mut seen)
                .into_iter()
                .map(|m| m.url.path().to_string())
                .collect();
        assert_eq!(first_two, vec!["/p1", "/p2"]);
        assert_eq!(us_q.total_mirrors, 4);
        assert_eq!(us_q.untested.len(), 2);
        let rest: Vec<String> =
            take_stage2_mirrors(&mut us_q.untested, 10, &counts, &blocked, &mut seen)
                .into_iter()
                .map(|m| m.url.path().to_string())
                .collect();
        assert_eq!(rest, vec!["/p3", "/p4"]);
        assert!(us_q.untested.is_empty());
        assert_eq!(us_q.total_mirrors, 4);
    }

    #[test]
    fn select_stage1_probes_prefers_single_country_domains_and_distinct_host_port() {
        let mut mirrors: Vec<Mirror> = Vec::new();
        let mut add = |cc: Option<&str>, urls: &[&str]| {
            mirrors.extend(urls.iter().map(|u| make_mirror(u, cc)));
        };

        // KR: single-country domains preferred over cicku.me & niranjan.co, preserving earliest tie-break.
        add(
            Some("KR"),
            &[
                "https://kr.mirrors.cicku.me/arch/",
                "https://kr.arch.niranjan.co/arch/",
                "https://ftp.kaist.ac.kr/ArchLinux/",
                "https://mirror.navercorp.com/archlinux/",
            ],
        );
        // NZ: multi-country only -> ascending country count (small=2, niranjan=3, cicku=5).
        add(
            Some("NZ"),
            &[
                "https://nz.mirrors.cicku.me/arch/",
                "https://nz.arch.niranjan.co/arch/",
                "https://nz.small.shared.net/arch/",
            ],
        );
        // SE: single-country domain + IP literal before multi-country operators.
        add(
            Some("SE"),
            &[
                "https://se.mirrors.cicku.me/arch/",
                "https://osbeck.com/arch/",
                "http://198.51.100.10/arch/",
                "https://se.small.shared.net/arch/",
            ],
        );
        // US: duplicate (host, port) in slots 0 and 1 -> fallback picks distinct port at index 2.
        add(
            Some("US"),
            &[
                "http://Mirror.Example/p1",
                "http://mirror.example/p2",
                "https://mirror.example/p3",
                "http://mirror.example/p4",
            ],
        );
        // GB: distinct (host, port) fallback with higher country count beats duplicate (host, port) with count=1.
        add(
            Some("GB"),
            &[
                "http://gb.only.example/a",
                "http://gb.only.example/b",
                "https://gb.mirrors.cicku.me/arch/",
            ],
        );
        // DE: all mirrors share one (host, port) -> fallback preserves earliest upstream order.
        add(
            Some("DE"),
            &[
                "http://127.0.0.1:8080/a",
                "http://127.0.0.1:8080/b",
                "http://127.0.0.1:8080/c",
            ],
        );
        // CA: single mirror -> no fallback.
        add(Some("CA"), &["http://[::1]:9090/only"]);
        // FR: excluded -> does not contribute to parent domain counts.
        add(
            Some("FR"),
            &[
                "https://fr.mirrors.cicku.me/arch/",
                "https://fr.arch.niranjan.co/arch/",
            ],
        );
        // AU: trailing dot normalized on cicku.me.
        add(
            Some("AU"),
            &[
                "https://au.mirrors.cicku.me./arch/",
                "https://au.arch.niranjan.co/arch/",
                "https://mirror.aarnet.edu.au/pub/archlinux/",
            ],
        );

        let mut cfg = test_config();
        cfg.excluded_countries_set.insert("fr".to_string());

        let (map, _, _, counts) = prepare_country_queues(mirrors, &cfg);
        assert_eq!(counts.get("mirrors.cicku.me").copied(), Some(5));
        assert_eq!(counts.get("arch.niranjan.co").copied(), Some(3));
        assert_eq!(counts.get("small.shared.net").copied(), Some(2));

        let probe_urls = |cc: &str| {
            let q = &map[Country::from_str(cc).unwrap()];
            let (p_idx, fb_idx) = select_stage1_probes(q).unwrap();
            assert_eq!(p_idx, 0, "pre-sorted queue must always select primary index 0");
            (
                q.untested[p_idx].url.as_str().to_string(),
                fb_idx.map(|i| (i, q.untested[i].url.as_str().to_string())),
            )
        };

        assert_eq!(
            probe_urls("KR"),
            (
                "https://ftp.kaist.ac.kr/ArchLinux/".to_string(),
                Some((1, "https://mirror.navercorp.com/archlinux/".to_string()))
            )
        );
        assert_eq!(
            probe_urls("NZ"),
            (
                "https://nz.small.shared.net/arch/".to_string(),
                Some((1, "https://nz.arch.niranjan.co/arch/".to_string()))
            )
        );
        assert_eq!(
            probe_urls("SE"),
            (
                "https://osbeck.com/arch/".to_string(),
                Some((1, "http://198.51.100.10/arch/".to_string()))
            )
        );
        assert_eq!(
            probe_urls("US"),
            (
                "http://mirror.example/p1".to_string(),
                Some((2, "https://mirror.example/p3".to_string()))
            )
        );
        assert_eq!(
            probe_urls("GB"),
            (
                "http://gb.only.example/a".to_string(),
                Some((2, "https://gb.mirrors.cicku.me/arch/".to_string()))
            )
        );
        assert_eq!(
            probe_urls("DE"),
            (
                "http://127.0.0.1:8080/a".to_string(),
                Some((1, "http://127.0.0.1:8080/b".to_string()))
            )
        );
        assert_eq!(
            probe_urls("CA"),
            ("http://[::1]:9090/only".to_string(), None)
        );
        assert_eq!(
            probe_urls("AU"),
            (
                "https://mirror.aarnet.edu.au/pub/archlinux/".to_string(),
                Some((1, "https://au.arch.niranjan.co/arch/".to_string()))
            )
        );
    }

    #[test]
    fn run_stage1_sweep_preserves_upstream_order_across_unused_fallback_failures_and_zero_yield() {
        let server = LocalHttpServer::start(|path| match path {
            "/de-ok1" | "/nl-ok2" | "/in-fb-ok" => RouteResponse::Chunked {
                chunk_size: 4096,
                chunks: 2,
                delay: Duration::from_millis(2),
                header_delay: Duration::ZERO,
            },
            "/in-cdn-ok" | "/se-cdn-ok" => RouteResponse::WithHeaders {
                headers: vec![("CF-Ray", "edge-1-IAD")],
                inner: Box::new(RouteResponse::Chunked {
                    chunk_size: 4096,
                    chunks: 2,
                    delay: Duration::from_millis(2),
                    header_delay: Duration::ZERO,
                }),
            },
            _ => RouteResponse::Fixed {
                status: 503,
                body: b"down".to_vec(),
                keep_alive: false,
                chunk_delay: None,
            },
        });
        let addr = server.addr();
        let port = addr.port();

        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .resolve("de.cdn.example", addr)
            .resolve("au.cdn.example", addr)
            .resolve("nl.cdn.example", addr)
            .resolve("pl.cdn.example", addr)
            .resolve("local1.de.example", addr)
            .resolve("local2.de.example", addr)
            .resolve("local3.de.example", addr)
            .resolve("local1.au.example", addr)
            .resolve("local1.nl.example", addr)
            .resolve("local2.nl.example", addr)
            .resolve("local3.nl.example", addr)
            .resolve("local1.pl.example", addr)
            .resolve("in-cdn.example", addr)
            .resolve("in-fb.example", addr)
            .resolve("in-rest.example", addr)
            .resolve("se-cdn.example", addr)
            .build()
            .unwrap();

        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(8));
        let cfg = Arc::new(test_config());

        let paths_for = |map: &HashMap<&Country, CountryQueue>, cc: &str| -> Vec<String> {
            map[Country::from_str(cc).unwrap()]
                .untested
                .iter()
                .map(|m| m.url.path().to_string())
                .collect()
        };

        // Case A: zero total results still removes only attempted indices and preserves upstream order.
        {
            let mirrors = vec![
                make_mirror(&format!("http://de.cdn.example:{port}/de-cdn"), Some("DE")),
                make_mirror(
                    &format!("http://local1.de.example:{port}/de-fail1"),
                    Some("DE"),
                ),
                make_mirror(
                    &format!("http://local2.de.example:{port}/de-fail2"),
                    Some("DE"),
                ),
                make_mirror(
                    &format!("http://local3.de.example:{port}/de-untouched"),
                    Some("DE"),
                ),
                make_mirror(&format!("http://au.cdn.example:{port}/au-cdn"), Some("AU")),
                make_mirror(
                    &format!("http://local1.au.example:{port}/au-fail1"),
                    Some("AU"),
                ),
            ];
            let (mut map, _, _, counts) = prepare_country_queues(mirrors, &cfg);
            let (tx_progress, _rx_progress) = mpsc::channel();
            let Stage1Outcome {
                results,
                blocked_multi_country_parents: blocked,
                any_http_response,
            } = run_stage1_sweep(
                &mut map,
                &counts,
                &client,
                &cfg,
                &runtime,
                &semaphore,
                &tx_progress,
            );
            assert!(results.is_empty());
            assert!(blocked.is_empty());
            assert!(any_http_response);
            assert_eq!(paths_for(&map, "DE"), vec!["/de-untouched", "/de-cdn"]);
            assert!(paths_for(&map, "AU").is_empty());
        }

        // Case B: mixed outcomes with non-empty results remove only attempted indices while
        // preserving pre-sorted order (single-country mirrors ahead of multi-country mirrors):
        // - DE: primary (/de-ok1) succeeds, unused fallback (/de-unused-fb) stays ahead of /de-cdn.
        // - NL: primary (/nl-fail1) fails, fallback (/nl-ok2) succeeds; /nl-rest stays ahead of /nl-cdn.
        // - PL: primary (/pl-fail1, same host as /pl-same-host-untouched) fails, distinct-host fallback
        //   (/pl-cdn-fb-fail, idx 2) fails; /pl-same-host-untouched stays ahead of /pl-rest.
        {
            let mirrors = vec![
                make_mirror(&format!("http://de.cdn.example:{port}/de-cdn"), Some("DE")),
                make_mirror(
                    &format!("http://local1.de.example:{port}/de-ok1"),
                    Some("DE"),
                ),
                make_mirror(
                    &format!("http://local2.de.example:{port}/de-unused-fb"),
                    Some("DE"),
                ),
                make_mirror(
                    &format!("http://local3.de.example:{port}/de-rest"),
                    Some("DE"),
                ),
                make_mirror(&format!("http://nl.cdn.example:{port}/nl-cdn"), Some("NL")),
                make_mirror(
                    &format!("http://local1.nl.example:{port}/nl-fail1"),
                    Some("NL"),
                ),
                make_mirror(
                    &format!("http://local2.nl.example:{port}/nl-ok2"),
                    Some("NL"),
                ),
                make_mirror(
                    &format!("http://local3.nl.example:{port}/nl-rest"),
                    Some("NL"),
                ),
                make_mirror(
                    &format!("http://pl.cdn.example:{port}/pl-cdn-fb-fail"),
                    Some("PL"),
                ),
                make_mirror(
                    &format!("http://local1.pl.example:{port}/pl-fail1"),
                    Some("PL"),
                ),
                make_mirror(
                    &format!("http://local1.pl.example:{port}/pl-same-host-untouched"),
                    Some("PL"),
                ),
                make_mirror(
                    &format!("http://pl.cdn.example:{port}/pl-rest"),
                    Some("PL"),
                ),
            ];
            let (mut map, _, _, counts) = prepare_country_queues(mirrors, &cfg);
            let (tx_progress, _rx_progress) = mpsc::channel();
            let Stage1Outcome {
                results,
                blocked_multi_country_parents: blocked,
                any_http_response,
            } = run_stage1_sweep(
                &mut map,
                &counts,
                &client,
                &cfg,
                &runtime,
                &semaphore,
                &tx_progress,
            );
            assert_eq!(results.len(), 2);
            assert!(blocked.is_empty());
            assert!(any_http_response);
            assert_eq!(
                paths_for(&map, "DE"),
                vec!["/de-unused-fb", "/de-rest", "/de-cdn"]
            );
            assert_eq!(paths_for(&map, "NL"), vec!["/nl-rest", "/nl-cdn"]);
            assert_eq!(
                paths_for(&map, "PL"),
                vec!["/pl-same-host-untouched", "/pl-rest"]
            );
        }

        // Case C: CDN-edge primary success removes both attempted indices when a distinct-host
        // fallback runs (IN), leaves an unprobed same-host second path queued (SE), and reports
        // distinct succeeded countries (2/2) despite producing 3 results.
        {
            let mirrors = vec![
                make_mirror(&format!("http://in-cdn.example:{port}/in-cdn-ok"), Some("IN")),
                make_mirror(&format!("http://in-fb.example:{port}/in-fb-ok"), Some("IN")),
                make_mirror(
                    &format!("http://in-rest.example:{port}/in-untouched"),
                    Some("IN"),
                ),
                make_mirror(&format!("http://se-cdn.example:{port}/se-cdn-ok"), Some("SE")),
                make_mirror(
                    &format!("http://se-cdn.example:{port}/se-samehost"),
                    Some("SE"),
                ),
            ];
            let (mut map, _, _, counts) = prepare_country_queues(mirrors, &cfg);
            let (tx_progress, rx_progress) = mpsc::channel();
            let Stage1Outcome {
                results,
                blocked_multi_country_parents: blocked,
                any_http_response,
            } = run_stage1_sweep(
                &mut map,
                &counts,
                &client,
                &cfg,
                &runtime,
                &semaphore,
                &tx_progress,
            );
            drop(tx_progress);
            let progress: Vec<String> = rx_progress.into_iter().collect();
            assert_eq!(results.len(), 3);
            assert!(blocked.is_empty());
            assert!(any_http_response);
            assert!(
                progress.iter().any(|l| l == "STAGE 1: 2/2 COUNTRIES SUCCEEDED"),
                "expected distinct country count 2/2, got {progress:?}"
            );
            assert_eq!(paths_for(&map, "IN"), vec!["/in-untouched"]);
            assert_eq!(paths_for(&map, "SE"), vec!["/se-samehost"]);
        }

        let stats = server.stop();
        assert_eq!(stats.hits.get("/de-fail1").copied(), Some(1));
        assert_eq!(stats.hits.get("/de-fail2").copied(), Some(1));
        assert_eq!(stats.hits.get("/de-untouched").copied().unwrap_or(0), 0);
        assert_eq!(stats.hits.get("/de-unused-fb").copied().unwrap_or(0), 0);
        assert_eq!(stats.hits.get("/pl-cdn-fb-fail").copied(), Some(1));
        assert_eq!(stats.hits.get("/pl-fail1").copied(), Some(1));
        assert_eq!(
            stats
                .hits
                .get("/pl-same-host-untouched")
                .copied()
                .unwrap_or(0),
            0
        );
        assert_eq!(stats.hits.get("/in-cdn-ok").copied(), Some(1));
        assert_eq!(stats.hits.get("/in-fb-ok").copied(), Some(1));
        assert_eq!(stats.hits.get("/in-untouched").copied().unwrap_or(0), 0);
        assert_eq!(stats.hits.get("/se-cdn-ok").copied(), Some(1));
        assert_eq!(stats.hits.get("/se-samehost").copied().unwrap_or(0), 0);
    }

    #[test]
    fn stage1_and_stage2_prefer_single_country_mirrors_preserving_tie_order() {
        let server = LocalHttpServer::start(|_| RouteResponse::Chunked {
            chunk_size: 4096,
            chunks: 2,
            delay: Duration::from_millis(2),
            header_delay: Duration::ZERO,
        });
        let addr = server.addr();
        let port = addr.port();

        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .resolve("de.cdn.example", addr)
            .resolve("au.cdn.example", addr)
            .resolve("local1.de.example", addr)
            .resolve("local2.de.example", addr)
            .resolve("local3.de.example", addr)
            .resolve("local4.de.example", addr)
            .resolve("local1.au.example", addr)
            .build()
            .unwrap();

        let mut cfg = test_config();
        cfg.country_neighbors_per_country = 0;
        cfg.country_test_mirrors_per_country = 2;
        cfg.top_mirrors_number_to_retest = 0;
        cfg.min_bytes_per_mirror = 1024;
        cfg.min_per_mirror = 15;
        cfg.max_per_mirror = 200;
        cfg.concurrency = 4;

        let mirrors = vec![
            // DE: top-ranked multi-country CDN followed by 4 distinct single-country hosts.
            make_mirror(&format!("http://de.cdn.example:{port}/de-cdn"), Some("DE")),
            make_mirror(
                &format!("http://local1.de.example:{port}/de-local1"),
                Some("DE"),
            ),
            make_mirror(
                &format!("http://local2.de.example:{port}/de-local2"),
                Some("DE"),
            ),
            make_mirror(
                &format!("http://local3.de.example:{port}/de-local3"),
                Some("DE"),
            ),
            make_mirror(
                &format!("http://local4.de.example:{port}/de-local4"),
                Some("DE"),
            ),
            // AU: shares cdn.example parent domain (count=2) + 1 single-country host.
            make_mirror(&format!("http://au.cdn.example:{port}/au-cdn"), Some("AU")),
            make_mirror(
                &format!("http://local1.au.example:{port}/au-local1"),
                Some("AU"),
            ),
        ];

        let (tx_progress, rx_progress) = mpsc::channel();
        let (tx_results, rx_results) = mpsc::channel();
        test_speed_by_countries_with_client(mirrors, Arc::new(cfg), client, tx_progress, tx_results);

        let _progress: Vec<String> = rx_progress.into_iter().collect();
        let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
        let stats = server.stop();

        // Stage 1 joins completely before Stage 2 starts, and Stage 3 is disabled (retest = 0).
        // Therefore request_log[..2] is strictly Stage 1 and request_log[2..] is strictly Stage 2.
        assert_eq!(
            stats.request_log.len(),
            5,
            "expected 2 Stage 1 + 3 Stage 2 requests, request_log={:?}",
            stats.request_log
        );
        let stage1_paths: HashSet<&str> =
            stats.request_log[..2].iter().map(String::as_str).collect();
        let stage2_paths: HashSet<&str> =
            stats.request_log[2..].iter().map(String::as_str).collect();

        // Stage 1 probed single-country hosts first in both DE and AU.
        assert_eq!(stage1_paths, HashSet::from(["/de-local1", "/au-local1"]));

        // Stage 2 (deepen_per_country = 2) filled DE from single-country mirrors in tie order
        // [/de-local2, /de-local3] and fell through to AU's sole remaining /au-cdn,
        // leaving /de-local4 and /de-cdn untouched.
        assert_eq!(
            stage2_paths,
            HashSet::from(["/de-local2", "/de-local3", "/au-cdn"])
        );
        assert_eq!(stats.hits.get("/de-local4").copied().unwrap_or(0), 0);
        assert_eq!(stats.hits.get("/de-cdn").copied().unwrap_or(0), 0);
        assert_eq!(results.len(), 5);
        assert!(results.iter().any(|r| r.item.url.path() == "/au-cdn"));
    }

    #[test]
    fn select_stage2_seeds_returns_deduplicated_speed_and_conn_union() {
        let mk = |cc: &str, speed_bytes: usize, conn_ms: u64| {
            SpeedTestResult::new(
                make_mirror(&format!("http://{cc}.example/0"), Some(cc)),
                speed_bytes,
                Duration::from_secs(1),
                Duration::from_millis(conn_ms),
                false,
            )
        };

        // Case 1: Completely disjoint top-4 speed vs top-4 conn -> 8 seeds, 4 neighbor origins.
        let disjoint = vec![
            mk("AU", 100_000, 90),
            mk("NZ", 90_000, 85),
            mk("JP", 80_000, 80),
            mk("KR", 70_000, 75),
            mk("DE", 10_000, 5),
            mk("NL", 10_000, 10),
            mk("PL", 10_000, 15),
            mk("CZ", 10_000, 20),
            mk("BR", 5_000, 200),
        ];
        let (seeds, origins) = select_stage2_seeds(&disjoint);
        let seed_codes: Vec<&str> = seeds.iter().map(|c| c.code.as_str()).collect();
        let origin_codes: Vec<&str> = origins.iter().map(|c| c.code.as_str()).collect();
        assert_eq!(seed_codes, vec!["AU", "NZ", "JP", "KR", "DE", "NL", "PL", "CZ"]);
        assert_eq!(origin_codes, vec!["AU", "NZ", "DE", "NL"]);

        // Case 2: Complete overlap -> 4 seeds, 2 neighbor origins.
        let overlap = vec![
            mk("DE", 100_000, 5),
            mk("NL", 90_000, 10),
            mk("PL", 80_000, 15),
            mk("CZ", 70_000, 20),
            mk("US", 10_000, 100),
        ];
        let (seeds, origins) = select_stage2_seeds(&overlap);
        let seed_codes: Vec<&str> = seeds.iter().map(|c| c.code.as_str()).collect();
        let origin_codes: Vec<&str> = origins.iter().map(|c| c.code.as_str()).collect();
        assert_eq!(seed_codes, vec!["DE", "NL", "PL", "CZ"]);
        assert_eq!(origin_codes, vec!["DE", "NL"]);

        // Case 3: Deterministic tie-breaking by secondary metric then country code.
        let tied = vec![
            mk("FR", 50_000, 20),
            mk("BE", 50_000, 20),
            mk("AT", 50_000, 10),
            mk("CH", 40_000, 10),
            mk("DK", 30_000, 10),
        ];
        let (seeds, _) = select_stage2_seeds(&tied);
        let seed_codes: Vec<&str> = seeds.iter().map(|c| c.code.as_str()).collect();
        // Speed order: AT (50k, 10ms), BE (50k, 20ms), FR (50k, 20ms), CH (40k, 10ms)
        // Conn order: AT (10ms, 50k), CH (10ms, 40k), DK (10ms, 30k), BE (20ms, 50k)
        assert_eq!(seed_codes, vec!["AT", "BE", "FR", "CH", "DK"]);
    }

    #[test]
    fn stage1_falls_back_to_second_mirror_and_never_retests_attempted_indices() {
        let server = LocalHttpServer::start(|path| match path {
            "/de1" => RouteResponse::Fixed {
                status: 503,
                body: b"unavailable".to_vec(),
                keep_alive: false,
                chunk_delay: None,
            },
            "/de3" => RouteResponse::Chunked {
                chunk_size: 32_768,
                chunks: 2,
                delay: Duration::from_millis(2),
                header_delay: Duration::ZERO,
            },
            _ => RouteResponse::Chunked {
                chunk_size: 2048,
                chunks: 3,
                delay: Duration::from_millis(15),
                header_delay: Duration::ZERO,
            },
        });

        let mut cfg = test_config();
        cfg.country_test_mirrors_per_country = 2;
        cfg.top_mirrors_number_to_retest = 2;

        let mirrors = vec![
            make_mirror(&server.url("/de1"), Some("DE")),
            make_mirror(&server.url("/de2"), Some("DE")),
            make_mirror(&server.url("/de3"), Some("DE")),
            make_mirror(&server.url("/de4"), Some("DE")),
        ];

        let (tx_progress, rx_progress) = mpsc::channel();
        let (tx_results, rx_results) = mpsc::channel();
        test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

        let progress: Vec<String> = rx_progress.into_iter().collect();
        let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
        let hits = server.stop().hits;

        assert!(
            progress
                .iter()
                .any(|l| l == "STAGE 1: 1/1 COUNTRIES SUCCEEDED"),
            "expected DE fallback to succeed in Stage 1, got {progress:?}"
        );
        assert!(
            progress.iter().any(|l| l == "STAGE 2: DEEPENING DE"),
            "expected Stage 2 deepening on DE, got {progress:?}"
        );
        assert_eq!(results.len(), 3);
        assert_eq!(results[0].item.url.path(), "/de3");
        // /de1 failed in Stage 1 and must never be re-tested in Stage 2 or fallback.
        assert_eq!(hits.get("/de1").copied(), Some(1));
        // /de2 succeeded as Stage 1 fallback; may only be hit again if it entered Stage 3 top-2.
        assert!(matches!(hits.get("/de2").copied(), Some(1 | 2)));
        // /de3 won #1 -> 1 Stage 2 + 1 Stage 3 retest.
        assert_eq!(hits.get("/de3").copied(), Some(2));
        // /de4 tested in Stage 2 (plus optional Stage 3 if it beat /de2).
        assert!(matches!(hits.get("/de4").copied(), Some(1 | 2)));
        // Total hits across /de2, /de3, /de4 = 3 initial + 2 Stage 3 retests = 5.
        let non_failed_hits: usize = ["/de2", "/de3", "/de4"]
            .iter()
            .map(|p| hits.get(*p).copied().unwrap_or(0))
            .sum();
        assert_eq!(non_failed_hits, 5, "hits={hits:?}");
    }

    #[test]
    fn stage1_uses_config_timeouts_without_hidden_caps_above_eight_countries() {
        // 9 active countries (> 8):
        // - /DE returns headers after 2100ms (> old 2000ms Stage 1 cap, within per_mirror_timeout=3000ms)
        //   and crosses the 11 KB byte floor after ~770ms (> old 600ms Stage 1 cap, within max_per_mirror=1200ms).
        // - The other 8 countries finish quickly so all 9 must succeed directly in Stage 1.
        let server = LocalHttpServer::start(|path| {
            if path == "/DE" {
                RouteResponse::Chunked {
                    chunk_size: 1500,
                    chunks: 8,
                    delay: Duration::from_millis(110),
                    header_delay: Duration::from_millis(2100),
                }
            } else {
                RouteResponse::Chunked {
                    chunk_size: 4096,
                    chunks: 3,
                    delay: Duration::from_millis(5),
                    header_delay: Duration::ZERO,
                }
            }
        });

        let mut cfg = test_config();
        cfg.per_mirror_timeout = 3000;
        cfg.min_per_mirror = 50;
        cfg.max_per_mirror = 1200;
        cfg.min_bytes_per_mirror = 11_000;
        cfg.top_mirrors_number_to_retest = 1;
        cfg.concurrency = 16;

        let codes = ["DE", "NL", "FR", "PL", "CZ", "AT", "CH", "BE", "SE"];
        let mirrors: Vec<Mirror> = codes
            .iter()
            .map(|cc| make_mirror(&server.url(&format!("/{cc}")), Some(cc)))
            .collect();

        let (tx_progress, rx_progress) = mpsc::channel();
        let (tx_results, rx_results) = mpsc::channel();
        test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

        let progress: Vec<String> = rx_progress.into_iter().collect();
        let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
        server.stop();

        assert!(
            progress
                .iter()
                .any(|l| l == "STAGE 1: 9/9 COUNTRIES SUCCEEDED"),
            "> 8 countries must honor Config per_mirror_timeout and max_per_mirror without hidden caps, got {progress:?}"
        );
        assert!(
            !progress
                .iter()
                .any(|l| l.contains("TESTING REMAINING LABELED MIRRORS")),
            "unexpected fallback when Stage 1 succeeded, got {progress:?}"
        );
        assert_eq!(results.len(), 9);
        let de = results
            .iter()
            .find(|r| r.item.url.path() == "/DE")
            .expect("/DE must succeed in Stage 1");
        assert!(
            de.connection_time >= Duration::from_millis(2000),
            "expected /DE connection_time >= 2000ms, got {:?}",
            de.connection_time
        );
        assert!(
            de.elapsed >= Duration::from_millis(600),
            "expected /DE elapsed >= 600ms, got {:?}",
            de.elapsed
        );
    }

    #[test]
    fn dead_network_bailout_skips_labeled_fallback_only_above_eight_countries() {
        assert!(!SpeedTestError::ReqwestError("connect".into()).received_http_response());
        assert!(!SpeedTestError::ConnectTimeoutError.received_http_response());
        assert!(SpeedTestError::RedirectError("loop".into()).received_http_response());
        assert!(SpeedTestError::HttpStatusError(503).received_http_response());
        assert!(SpeedTestError::DownloadError("reset".into()).received_http_response());
        assert!(SpeedTestError::TooFewBytesDownloadedError.received_http_response());

        let server = LocalHttpServer::start(|path| {
            if path.ends_with("-ok") || path == "/unlabeled-ok" {
                RouteResponse::Chunked {
                    chunk_size: 4096,
                    chunks: 2,
                    delay: Duration::from_millis(2),
                    header_delay: Duration::ZERO,
                }
            } else if path == "/conn-DE-p1" {
                // Exceeds per_mirror_timeout (80ms) before headers -> ConnectTimeoutError.
                RouteResponse::Chunked {
                    chunk_size: 4096,
                    chunks: 1,
                    delay: Duration::ZERO,
                    header_delay: Duration::from_millis(250),
                }
            } else if path.starts_with("/conn-") || path.starts_with("/c8-") {
                RouteResponse::CloseWithoutResponse
            } else if path.starts_with("/http503-") {
                RouteResponse::Fixed {
                    status: 503,
                    body: b"down".to_vec(),
                    keep_alive: false,
                    chunk_delay: None,
                }
            } else if path.starts_with("/redir-") {
                RouteResponse::WithHeaders {
                    headers: vec![("Location", "/redir-loop")],
                    inner: Box::new(RouteResponse::Fixed {
                        status: 302,
                        body: Vec::new(),
                        keep_alive: false,
                        chunk_delay: None,
                    }),
                }
            } else {
                panic!("unexpected path {path}");
            }
        });

        let base_cfg = || {
            let mut cfg = test_config();
            cfg.top_mirrors_number_to_retest = 2;
            cfg.concurrency = 16;
            cfg.concurrency_for_unlabeled = 4;
            cfg
        };

        // Direct check: a real 302 redirect loop maps through reqwest::Error::is_redirect()
        // into SpeedTestError::RedirectError(_) under a generous per_mirror_timeout.
        {
            let cfg = Arc::new(base_cfg());
            let client = speed_test_client().unwrap();
            let runtime = Runtime::new().unwrap();
            let semaphore = Arc::new(Semaphore::new(2));
            let (tx, _rx) = mpsc::channel();
            let res = runtime.block_on(test_single_mirror(
                make_mirror(&server.url("/redir-loop"), Some("US")),
                client.clone(),
                cfg,
                semaphore,
                tx,
            ));
            assert!(
                matches!(res, Err(SpeedTestError::RedirectError(_))),
                "expected RedirectError on 302 redirect loop, got {res:?}"
            );
            drop(client);
            runtime.shutdown_timeout(Duration::from_secs(1));
        }

        // Case 1: 9 active countries (> 8) where every Stage 1 probe fails before receiving
        // HTTP headers (mix of ConnectTimeoutError and pre-header connection closes) skips
        // labeled fallback, leaving 3rd mirrors untouched, while unlabeled mirrors still run.
        {
            let mut cfg = base_cfg();
            cfg.per_mirror_timeout = 80;
            let codes = ["DE", "NL", "FR", "PL", "CZ", "AT", "CH", "BE", "SE"];
            let mut mirrors: Vec<Mirror> = Vec::new();
            for cc in codes {
                mirrors.push(make_mirror(&server.url(&format!("/conn-{cc}-p1")), Some(cc)));
                mirrors.push(make_mirror(&server.url(&format!("/conn-{cc}-p2")), Some(cc)));
                mirrors.push(make_mirror(&server.url(&format!("/conn-{cc}-ok")), Some(cc)));
            }
            mirrors.push(make_mirror(&server.url("/unlabeled-ok"), None));

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();

            assert!(
                progress
                    .iter()
                    .any(|l| l == "STAGE 1: 0/9 COUNTRIES SUCCEEDED"),
                "expected 0/9 Stage 1 successes, got {progress:?}"
            );
            assert!(
                !progress
                    .iter()
                    .any(|l| l.contains("TESTING REMAINING LABELED MIRRORS")),
                "9-country pre-header failure Stage 1 must skip labeled fallback, got {progress:?}"
            );
            assert!(
                progress.iter().any(|l| l == "TESTING UNLABELED MIRRORS"),
                "unlabeled pass must still run on mixed input, got {progress:?}"
            );
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].item.url.path(), "/unlabeled-ok");
        }

        // Case 2: 9 active countries (> 8) whose Stage 1 probes receive HTTP 503 prove the
        // network is online: labeled fallback must run and recover all 9 healthy 3rd mirrors.
        {
            let codes = ["DE", "NL", "FR", "PL", "CZ", "AT", "CH", "BE", "SE"];
            let mut mirrors: Vec<Mirror> = Vec::new();
            for cc in codes {
                mirrors.push(make_mirror(
                    &server.url(&format!("/http503-{cc}-p1")),
                    Some(cc),
                ));
                mirrors.push(make_mirror(
                    &server.url(&format!("/http503-{cc}-p2")),
                    Some(cc),
                ));
                mirrors.push(make_mirror(
                    &server.url(&format!("/http503-{cc}-ok")),
                    Some(cc),
                ));
            }

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(base_cfg()), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();

            assert!(
                progress
                    .iter()
                    .any(|l| l == "STAGE 1: 0/9 COUNTRIES SUCCEEDED"),
                "expected 0/9 Stage 1 successes on 503 probes, got {progress:?}"
            );
            assert!(
                progress.iter().any(|l| {
                    l == "STAGE 1 YIELDED TOO FEW MIRRORS (0), TESTING REMAINING LABELED MIRRORS"
                }),
                "9-country HTTP 503 Stage 1 must run labeled fallback, got {progress:?}"
            );
            assert_eq!(results.len(), 9);
            assert!(results.iter().all(|r| r.item.url.path().ends_with("-ok")));
        }

        // Case 3: 9 active countries (> 8) whose Stage 1 probes hit 302 redirect loops also
        // prove the network is online: labeled fallback must run and recover all 9 healthy
        // 3rd mirrors (using base_cfg's 2000ms per_mirror_timeout for 11-hop chains).
        {
            let codes = ["DE", "NL", "FR", "PL", "CZ", "AT", "CH", "BE", "SE"];
            let mut mirrors: Vec<Mirror> = Vec::new();
            for cc in codes {
                mirrors.push(make_mirror(
                    &server.url(&format!("/redir-{cc}-p1")),
                    Some(cc),
                ));
                mirrors.push(make_mirror(
                    &server.url(&format!("/redir-{cc}-p2")),
                    Some(cc),
                ));
                mirrors.push(make_mirror(
                    &server.url(&format!("/redir-{cc}-ok")),
                    Some(cc),
                ));
            }

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(base_cfg()), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();

            assert!(
                progress
                    .iter()
                    .any(|l| l == "STAGE 1: 0/9 COUNTRIES SUCCEEDED"),
                "expected 0/9 Stage 1 successes on 302 redirect loops, got {progress:?}"
            );
            assert!(
                progress.iter().any(|l| {
                    l == "STAGE 1 YIELDED TOO FEW MIRRORS (0), TESTING REMAINING LABELED MIRRORS"
                }),
                "9-country 302 redirect-loop Stage 1 must run labeled fallback, got {progress:?}"
            );
            assert_eq!(results.len(), 9);
            assert!(results.iter().all(|r| r.item.url.path().ends_with("-ok")));
        }

        // Case 4: 8 active countries (<= 8) with pre-header connection failures still runs
        // labeled fallback (logged as STAGE 1 YIELDED TOO FEW MIRRORS) and recovers the 3rd mirrors.
        {
            let codes = ["DE", "NL", "FR", "PL", "CZ", "AT", "CH", "BE"];
            let mut mirrors: Vec<Mirror> = Vec::new();
            for cc in codes {
                mirrors.push(make_mirror(&server.url(&format!("/c8-{cc}-p1")), Some(cc)));
                mirrors.push(make_mirror(&server.url(&format!("/c8-{cc}-p2")), Some(cc)));
                mirrors.push(make_mirror(&server.url(&format!("/c8-{cc}-ok")), Some(cc)));
            }

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(base_cfg()), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();

            assert!(
                progress
                    .iter()
                    .any(|l| l == "STAGE 1: 0/8 COUNTRIES SUCCEEDED"),
                "expected 0/8 Stage 1 successes, got {progress:?}"
            );
            assert!(
                progress.iter().any(|l| {
                    l == "STAGE 1 YIELDED TOO FEW MIRRORS (0), TESTING REMAINING LABELED MIRRORS"
                }),
                "8-country zero-yield Stage 1 must log STAGE 1 fallback, got {progress:?}"
            );
            assert_eq!(results.len(), 8);
        }

        let hits = server.stop().hits;
        for cc in ["DE", "NL", "FR", "PL", "CZ", "AT", "CH", "BE", "SE"] {
            assert_eq!(
                hits.get(&format!("/conn-{cc}-ok")).copied().unwrap_or(0),
                0,
                "9-country offline bailout must leave /conn-{cc}-ok untouched, hits={hits:?}"
            );
            assert!(
                hits.get(&format!("/http503-{cc}-ok")).copied().unwrap_or(0) >= 1,
                "9-country HTTP 503 fallback must probe /http503-{cc}-ok, hits={hits:?}"
            );
            assert!(
                hits.get(&format!("/redir-{cc}-ok")).copied().unwrap_or(0) >= 1,
                "9-country 302 redirect-loop fallback must probe /redir-{cc}-ok, hits={hits:?}"
            );
        }
    }

    #[test]
    fn end_to_end_three_stage_pipeline_resists_cdn_outliers_deepens_and_recovers_neighbor() {
        let server = LocalHttpServer::start(|path| match path {
            // 3 fast "warm CDN" outlier countries (top 3 speed, moderate 35ms header delay)
            "/au1" | "/nz1" | "/jp1" => RouteResponse::Chunked {
                chunk_size: 49_152,
                chunks: 2,
                delay: Duration::from_millis(12),
                header_delay: Duration::from_millis(35),
            },
            // Local winner DE: low latency (0ms header delay) on /de1 so DE wins #1 conn_time,
            // and super-fast deeper mirror /de4 discovered in Stage 2.
            "/de1" => RouteResponse::Chunked {
                chunk_size: 16_384,
                chunks: 2,
                delay: Duration::from_millis(15),
                header_delay: Duration::ZERO,
            },
            "/de4" => RouteResponse::Chunked {
                chunk_size: 131_072,
                chunks: 2,
                delay: Duration::from_millis(10),
                header_delay: Duration::ZERO,
            },
            "/de2" | "/de3" | "/de5" => RouteResponse::Chunked {
                chunk_size: 1024,
                chunks: 3,
                delay: Duration::from_millis(15),
                header_delay: Duration::from_millis(10),
            },
            // Close DE neighbor NL: Stage 1 primary (/nl1) and fallback (/nl2) both fail,
            // but Stage 2 neighbor expansion discovers fast /nl3.
            "/nl1" | "/nl2" => RouteResponse::Fixed {
                status: 503,
                body: b"down".to_vec(),
                keep_alive: false,
                chunk_delay: None,
            },
            "/nl3" => RouteResponse::Chunked {
                chunk_size: 65_536,
                chunks: 2,
                delay: Duration::from_millis(10),
                header_delay: Duration::ZERO,
            },
            // Slow/high-latency distant countries: should be probed in Stage 1 only, not deepened.
            _ => RouteResponse::Chunked {
                chunk_size: 512,
                chunks: 4,
                delay: Duration::from_millis(20),
                header_delay: Duration::from_millis(80),
            },
        });

        let mut cfg = test_config();
        cfg.country_neighbors_per_country = 1;
        cfg.country_test_mirrors_per_country = 3;
        cfg.top_mirrors_number_to_retest = 3;
        cfg.min_bytes_per_mirror = 1024;
        cfg.min_per_mirror = 15;
        cfg.max_per_mirror = 150;
        cfg.concurrency = 4;

        let mirrors = vec![
            make_mirror(&server.url("/au1"), Some("AU")),
            make_mirror(&server.url("/nz1"), Some("NZ")),
            make_mirror(&server.url("/jp1"), Some("JP")),
            make_mirror(&server.url("/de1"), Some("DE")),
            make_mirror(&server.url("/de2"), Some("DE")),
            make_mirror(&server.url("/de3"), Some("DE")),
            make_mirror(&server.url("/de4"), Some("DE")),
            make_mirror(&server.url("/de5"), Some("DE")),
            make_mirror(&server.url("/nl1"), Some("NL")),
            make_mirror(&server.url("/nl2"), Some("NL")),
            make_mirror(&server.url("/nl3"), Some("NL")),
            make_mirror(&server.url("/br1"), Some("BR")),
            make_mirror(&server.url("/br2"), Some("BR")),
            make_mirror(&server.url("/za1"), Some("ZA")),
            make_mirror(&server.url("/za2"), Some("ZA")),
            make_mirror(&server.url("/bo1"), Some("BO")),
            make_mirror(&server.url("/bo2"), Some("BO")),
            make_mirror(&server.url("/mx1"), Some("MX")),
            make_mirror(&server.url("/cl1"), Some("CL")),
            make_mirror(&server.url("/ar1"), Some("AR")),
        ];

        let (tx_progress, rx_progress) = mpsc::channel();
        let (tx_results, rx_results) = mpsc::channel();
        test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

        let progress: Vec<String> = rx_progress.into_iter().collect();
        let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
        let stats = server.stop();
        let hits = stats.hits;

        assert_eq!(
            stats.max_in_flight, 4,
            "expected static concurrency=4 to fill all 4 slots without exceeding 4, got {}",
            stats.max_in_flight
        );
        assert_eq!(
            stats.max_retest_in_flight, 1,
            "Stage 3 sequential retests must run with concurrency 1, got {}",
            stats.max_retest_in_flight
        );

        assert!(
            progress.iter().any(|l| l == "STAGE 1: PROBING 11 COUNTRIES..."),
            "expected 11-country Stage 1 sweep, got {progress:?}"
        );
        assert!(
            progress
                .iter()
                .any(|l| l == "STAGE 1: 10/11 COUNTRIES SUCCEEDED"),
            "expected 10/11 Stage 1 countries (all except NL), got {progress:?}"
        );
        assert!(
            progress
                .iter()
                .any(|l| l.starts_with("STAGE 2: DEEPENING ") && l.contains("DE") && l.contains("+ NEIGHBORS: ") && l.contains("NL")),
            "expected Stage 2 to deepen DE and add neighbor NL, got {progress:?}"
        );

        // DE's deeper mirror /de4 was discovered in Stage 2 and re-tested in Stage 3.
        assert_eq!(hits.get("/de1").copied(), Some(1));
        assert_eq!(hits.get("/de2").copied(), Some(1));
        assert_eq!(hits.get("/de3").copied(), Some(1));
        assert_eq!(hits.get("/de4").copied(), Some(2));
        // /de5 is index 4; deepen_per_country = max(country_test_mirrors_per_country=3, ceil(3/4)=1) = 3 -> takes /de2, /de3, /de4.
        assert_eq!(hits.get("/de5").copied().unwrap_or(0), 0);

        // NL primary & fallback failed in Stage 1 and were never re-tested; /nl3 recovered in Stage 2.
        assert_eq!(hits.get("/nl1").copied(), Some(1));
        assert_eq!(hits.get("/nl2").copied(), Some(1));
        assert!(
            matches!(hits.get("/nl3").copied(), Some(1 | 2)),
            "expected /nl3 tested in Stage 2 (and optionally Stage 3), hits={hits:?}"
        );

        // Distant non-seed countries were only probed once in Stage 1 (second mirrors untouched).
        for untouched in ["/br2", "/za2", "/bo2"] {
            assert_eq!(
                hits.get(untouched).copied().unwrap_or(0),
                0,
                "distant non-seed mirror {untouched} must remain untested, hits={hits:?}"
            );
        }

        // Results are strictly sorted descending by speed and /de4 is in the top results.
        for pair in results.windows(2) {
            assert!(
                pair[0].speed >= pair[1].speed,
                "final results must be sorted descending by speed"
            );
        }
        assert!(
            results.iter().any(|r| r.item.url.path() == "/de4"),
            "expected /de4 in final results"
        );
        assert!(
            results.iter().any(|r| r.item.url.path() == "/nl3"),
            "expected recovered neighbor /nl3 in final results"
        );
    }

    #[test]
    fn stage3_boundary_crossing_reorders_slowed_retest_below_other_results() {
        let flaky_hits = Arc::new(AtomicUsize::new(0));
        let flaky_hits_server = Arc::clone(&flaky_hits);
        let server = LocalHttpServer::start(move |path| match path {
            "/flaky" => {
                let hit = flaky_hits_server.fetch_add(1, Ordering::SeqCst);
                if hit == 0 {
                    // Stage 1: super fast -> wins #1 and enters Stage 3 top-1 retest
                    RouteResponse::Chunked {
                        chunk_size: 65_536,
                        chunks: 2,
                        delay: Duration::from_millis(1),
                        header_delay: Duration::ZERO,
                    }
                } else {
                    // Stage 3 retest: drops to very slow (~16 KB/s)
                    RouteResponse::Chunked {
                        chunk_size: 512,
                        chunks: 4,
                        delay: Duration::from_millis(30),
                        header_delay: Duration::ZERO,
                    }
                }
            }
            "/steady" => RouteResponse::Chunked {
                chunk_size: 16_384,
                chunks: 2,
                delay: Duration::from_millis(4),
                header_delay: Duration::ZERO,
            },
            _ => unreachable!(),
        });

        let mut cfg = test_config();
        cfg.top_mirrors_number_to_retest = 1;
        cfg.min_bytes_per_mirror = 1024;
        cfg.min_per_mirror = 15;
        cfg.max_per_mirror = 150;

        let mirrors = vec![
            make_mirror(&server.url("/flaky"), Some("US")),
            make_mirror(&server.url("/steady"), Some("DE")),
        ];

        let (tx_progress, rx_progress) = mpsc::channel();
        let (tx_results, rx_results) = mpsc::channel();
        test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

        let _progress: Vec<String> = rx_progress.into_iter().collect();
        let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
        let hits = server.stop().hits;

        assert_eq!(hits.get("/flaky").copied(), Some(2));
        assert_eq!(hits.get("/steady").copied(), Some(1));
        assert_eq!(results.len(), 2);
        assert_eq!(
            results[0].item.url.path(),
            "/steady",
            "steady unretested mirror must outrank slowed retested /flaky: {:?}",
            results
                .iter()
                .map(|r| (r.item.url.path(), r.speed))
                .collect::<Vec<_>>()
        );
        assert_eq!(results[1].item.url.path(), "/flaky");
        assert!(results[0].speed > results[1].speed);
    }

    #[test]
    fn filtered_single_country_satisfies_high_retest_count_without_low_yield_fallback() {
        let server = LocalHttpServer::start(|_| RouteResponse::Chunked {
            chunk_size: 4096,
            chunks: 2,
            delay: Duration::from_millis(2),
            header_delay: Duration::ZERO,
        });

        let mut cfg = test_config();
        cfg.country_test_mirrors_per_country = 2;
        cfg.top_mirrors_number_to_retest = 7;

        let mirrors: Vec<Mirror> = (1..=10)
            .map(|i| make_mirror(&server.url(&format!("/m{i}")), Some("US")))
            .collect();

        let (tx_progress, rx_progress) = mpsc::channel();
        let (tx_results, rx_results) = mpsc::channel();
        test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

        let progress: Vec<String> = rx_progress.into_iter().collect();
        let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
        let hits = server.stop().hits;

        assert!(
            progress.iter().any(|l| l == "STAGE 2: DEEPENING US"),
            "expected Stage 2 deepening on US, got {progress:?}"
        );
        assert!(
            !progress
                .iter()
                .any(|l| l.contains("STAGE 2 YIELDED TOO FEW MIRRORS")),
            "per_seed_floor should satisfy top_retest=7 inside Stage 2, got {progress:?}"
        );
        assert!(
            !progress
                .iter()
                .any(|l| l.contains("TESTING UNLABELED MIRRORS")),
            "unexpected unlabeled pass: {progress:?}"
        );
        // 1 from Stage 1 (/m1) + 7 from Stage 2 (/m2../m8) = 8 results; /m9 & /m10 untouched.
        assert_eq!(results.len(), 8);
        for untouched in ["/m9", "/m10"] {
            assert_eq!(
                hits.get(untouched).copied().unwrap_or(0),
                0,
                "expected {untouched} to remain untested, hits={hits:?}"
            );
        }
    }

    #[test]
    fn low_yield_fallback_handles_partial_exhausted_and_sufficient_sets() {
        // (a) Partial yield (< min(labeled_total, top_retest)) with untested mirrors remaining
        // triggers fallback ONLY for truly untested indices under config.concurrency (not concurrency_for_unlabeled).
        {
            let server = LocalHttpServer::start(|path| {
                if matches!(path, "/m2" | "/m3" | "/m4") {
                    RouteResponse::Fixed {
                        status: 503,
                        body: b"unavailable".to_vec(),
                        keep_alive: false,
                        chunk_delay: None,
                    }
                } else {
                    RouteResponse::Chunked {
                        chunk_size: 4096,
                        chunks: 2,
                        delay: Duration::from_millis(30),
                        header_delay: Duration::ZERO,
                    }
                }
            });
            let mut cfg = test_config();
            cfg.concurrency = 2;
            cfg.concurrency_for_unlabeled = 40;
            cfg.max_per_mirror = 250;
            cfg.country_test_mirrors_per_country = 2;
            cfg.top_mirrors_number_to_retest = 3;

            let mirrors: Vec<Mirror> = (1..=8)
                .map(|i| make_mirror(&server.url(&format!("/m{i}")), Some("US")))
                .collect();

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
            let stats = server.stop();
            let hits = stats.hits;

            assert!(
                progress.iter().any(|l| {
                    l == "STAGE 2 YIELDED TOO FEW MIRRORS (1), TESTING REMAINING LABELED MIRRORS"
                }),
                "expected low-yield fallback log, got {progress:?}"
            );
            assert!(
                !progress
                    .iter()
                    .any(|l| l == "TESTING UNLABELED MIRRORS"),
                "labeled fallback must not run unlabeled pass, got {progress:?}"
            );
            assert_eq!(
                stats.max_in_flight, 2,
                "labeled fallback must run under config.concurrency=2 (not concurrency_for_unlabeled=40), got {}",
                stats.max_in_flight
            );
            assert_eq!(results.len(), 5);
            // Failed Stage 2 mirrors must never be re-tested in fallback.
            for failed in ["/m2", "/m3", "/m4"] {
                assert_eq!(
                    hits.get(failed).copied(),
                    Some(1),
                    "failed mirror {failed} must not be re-tested, hits={hits:?}"
                );
            }
            // Working mirrors: /m1 (Stage 1) and /m5..=/m8 (fallback), with top 3 retested in Stage 3 (total hits = 5 + 3 = 8).
            let working_hits: usize = ["/m1", "/m5", "/m6", "/m7", "/m8"]
                .iter()
                .map(|ok| {
                    let count = hits.get(*ok).copied().unwrap_or(0);
                    assert!(
                        matches!(count, 1 | 2),
                        "expected working mirror {ok} to be tested once (+ optional Stage 3 retest), hits={hits:?}"
                    );
                    count
                })
                .sum();
            assert_eq!(working_hits, 8, "expected 5 initial + 3 Stage 3 retests, hits={hits:?}");
        }

        // (b) Exhausted mirror set with fewer usable results than top_retest (0 untested remaining)
        // does NOT log labeled fallback or run unlabeled pass.
        {
            let server = LocalHttpServer::start(|path| {
                if matches!(path, "/m1" | "/m2") {
                    RouteResponse::Chunked {
                        chunk_size: 4096,
                        chunks: 2,
                        delay: Duration::from_millis(2),
                        header_delay: Duration::ZERO,
                    }
                } else {
                    RouteResponse::Fixed {
                        status: 503,
                        body: b"unavailable".to_vec(),
                        keep_alive: false,
                        chunk_delay: None,
                    }
                }
            });
            let mut cfg = test_config();
            cfg.country_test_mirrors_per_country = 2;
            cfg.top_mirrors_number_to_retest = 5;

            let mirrors: Vec<Mirror> = (1..=5)
                .map(|i| make_mirror(&server.url(&format!("/m{i}")), Some("US")))
                .collect();

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
            server.stop();

            assert!(
                !progress
                    .iter()
                    .any(|l| l.contains("TESTING REMAINING LABELED MIRRORS")),
                "exhausted mirror set must not log labeled fallback, got {progress:?}"
            );
            assert!(
                !progress
                    .iter()
                    .any(|l| l.contains("TESTING UNLABELED MIRRORS")),
                "exhausted mirror set must not run unlabeled pass, got {progress:?}"
            );
            assert_eq!(results.len(), 2);
        }

        // (c) Sufficient results (>= min_expected) with untested mirrors remaining does NOT trigger fallback.
        {
            let server = LocalHttpServer::start(|_| RouteResponse::Chunked {
                chunk_size: 4096,
                chunks: 2,
                delay: Duration::from_millis(2),
                header_delay: Duration::ZERO,
            });
            let mut cfg = test_config();
            cfg.country_test_mirrors_per_country = 2;
            cfg.top_mirrors_number_to_retest = 5;

            let mirrors: Vec<Mirror> = (1..=10)
                .map(|i| make_mirror(&server.url(&format!("/m{i}")), Some("US")))
                .collect();

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
            let hits = server.stop().hits;

            assert!(
                !progress
                    .iter()
                    .any(|l| l.contains("TESTING REMAINING LABELED MIRRORS")),
                "sufficient results must not trigger fallback, got {progress:?}"
            );
            assert_eq!(results.len(), 6); // 1 Stage 1 + 5 Stage 2
            for untested in ["/m7", "/m8", "/m9", "/m10"] {
                assert_eq!(
                    hits.get(untested).copied().unwrap_or(0),
                    0,
                    "expected {untested} to remain untested, hits={hits:?}"
                );
            }
        }
    }

    #[test]
    fn max_mirrors_to_output_raises_stage2_deepening_and_fallback_floor() {
        // (a) Single country: max_mirrors_to_output=7 raises per_seed_floor above top_retest=2
        // and country_test_mirrors_per_country=3 without triggering low-yield fallback.
        {
            let server = LocalHttpServer::start(|_| RouteResponse::Chunked {
                chunk_size: 4096,
                chunks: 2,
                delay: Duration::from_millis(2),
                header_delay: Duration::ZERO,
            });
            let mut cfg = test_config();
            cfg.country_test_mirrors_per_country = 3;
            cfg.top_mirrors_number_to_retest = 2;
            cfg.max_mirrors_to_output = Some(7);

            let mirrors: Vec<Mirror> = (1..=10)
                .map(|i| make_mirror(&server.url(&format!("/m{i}")), Some("US")))
                .collect();

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
            let hits = server.stop().hits;

            assert!(
                !progress
                    .iter()
                    .any(|l| l.contains("TESTING REMAINING LABELED MIRRORS")),
                "Stage 2 per_seed_floor should satisfy max_mirrors_to_output=7 directly, got {progress:?}"
            );
            // 1 Stage 1 (/m1) + 7 Stage 2 (/m2..=/m8) = 8 results; /m9 & /m10 untouched.
            assert_eq!(results.len(), 8);
            assert_eq!(hits.get("/m9").copied().unwrap_or(0), 0);
            assert_eq!(hits.get("/m10").copied().unwrap_or(0), 0);
        }

        // (b) When Stage 2 failures leave fewer results than max_mirrors_to_output,
        // min_expected triggers low-yield fallback to reach the output target.
        {
            let server = LocalHttpServer::start(|path| {
                if matches!(path, "/m2" | "/m3" | "/m4") {
                    RouteResponse::Fixed {
                        status: 503,
                        body: b"down".to_vec(),
                        keep_alive: false,
                        chunk_delay: None,
                    }
                } else {
                    RouteResponse::Chunked {
                        chunk_size: 4096,
                        chunks: 2,
                        delay: Duration::from_millis(2),
                        header_delay: Duration::ZERO,
                    }
                }
            });
            let mut cfg = test_config();
            cfg.country_test_mirrors_per_country = 2;
            cfg.top_mirrors_number_to_retest = 1;
            cfg.max_mirrors_to_output = Some(5);

            let mirrors: Vec<Mirror> = (1..=9)
                .map(|i| make_mirror(&server.url(&format!("/m{i}")), Some("US")))
                .collect();

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
            server.stop();

            assert!(
                progress.iter().any(|l| {
                    l == "STAGE 2 YIELDED TOO FEW MIRRORS (3), TESTING REMAINING LABELED MIRRORS"
                }),
                "max_mirrors_to_output=5 must raise min_expected above top_retest=1 and trigger fallback, got {progress:?}"
            );
            assert_eq!(results.len(), 6);
        }
    }

    #[test]
    fn country_test_mirrors_per_country_one_is_honored_on_seed_countries() {
        let server = LocalHttpServer::start(|_| RouteResponse::Chunked {
            chunk_size: 4096,
            chunks: 2,
            delay: Duration::from_millis(2),
            header_delay: Duration::ZERO,
        });

        let mut cfg = test_config();
        cfg.country_test_mirrors_per_country = 1;
        cfg.country_neighbors_per_country = 0;
        cfg.top_mirrors_number_to_retest = 4;

        // 4 countries (<= STAGE2_SEED_TOP_K) guarantee seed_countries.len() == 4, so
        // per_seed_floor = ceil(4 / 4) = 1 and deepen_per_country = max(1, 1) = 1
        // (whereas the removed STAGE2_MAX_AUTO_DEEPEN=5 floor would have deepened 4 per seed).
        let codes = ["DE", "NL", "FR", "PL"];
        let mut mirrors: Vec<Mirror> = Vec::new();
        for cc in codes {
            for idx in 1..=4 {
                mirrors.push(make_mirror(&server.url(&format!("/{cc}{idx}")), Some(cc)));
            }
        }

        let (tx_progress, _rx_progress) = mpsc::channel();
        let (tx_results, rx_results) = mpsc::channel();
        test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

        let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
        let hits = server.stop().hits;

        // 4 countries x (1 Stage 1 + 1 Stage 2) = 8 results; indices 3 and 4 remain untouched.
        assert_eq!(results.len(), 8);
        for cc in codes {
            assert_eq!(
                hits.get(&format!("/{cc}3")).copied().unwrap_or(0),
                0,
                "country_test_mirrors_per_country=1 must leave /{cc}3 untouched, hits={hits:?}"
            );
            assert_eq!(
                hits.get(&format!("/{cc}4")).copied().unwrap_or(0),
                0,
                "country_test_mirrors_per_country=1 must leave /{cc}4 untouched, hits={hits:?}"
            );
        }
    }

    #[test]
    fn stage2_neighbor_only_banner_and_empty_string_separators() {
        let server = LocalHttpServer::start(|path| {
            if matches!(path, "/nl1" | "/nl2") {
                RouteResponse::Fixed {
                    status: 503,
                    body: b"down".to_vec(),
                    keep_alive: false,
                    chunk_delay: None,
                }
            } else {
                RouteResponse::Chunked {
                    chunk_size: 4096,
                    chunks: 2,
                    delay: Duration::from_millis(2),
                    header_delay: Duration::ZERO,
                }
            }
        });

        let mut cfg = test_config();
        cfg.country_neighbors_per_country = 1;
        cfg.country_test_mirrors_per_country = 1;
        cfg.top_mirrors_number_to_retest = 2;

        // DE has only 1 mirror (consumed in Stage 1 -> deepened_codes is empty).
        // NL's Stage 1 primary and fallback fail so NL is not a seed, only a Stage 2 neighbor of DE.
        let mirrors = vec![
            make_mirror(&server.url("/de1"), Some("DE")),
            make_mirror(&server.url("/nl1"), Some("NL")),
            make_mirror(&server.url("/nl2"), Some("NL")),
            make_mirror(&server.url("/nl3"), Some("NL")),
            make_mirror(&server.url("/unlabeled"), None),
        ];

        let (tx_progress, rx_progress) = mpsc::channel();
        let (tx_results, _rx_results) = mpsc::channel();
        test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

        let progress: Vec<String> = rx_progress.into_iter().collect();
        server.stop();

        assert!(
            progress.iter().any(|l| l == "STAGE 2: NEIGHBORS: NL"),
            "neighbor-only Stage 2 must print STAGE 2: NEIGHBORS: NL without DEEPENING, got {progress:?}"
        );
        assert!(
            !progress.iter().any(|l| l.contains('\n')),
            "section separators must use empty strings instead of embedded newlines, got {progress:?}"
        );
    }

    #[test]
    fn cdn_edge_header_detection_tags_known_anycast_headers_and_ignores_generic_cache_headers() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert!(!has_cdn_edge_header(&headers));
        headers.insert("via", "1.1 varnish".parse().unwrap());
        headers.insert("x-cache", "HIT".parse().unwrap());
        assert!(
            !has_cdn_edge_header(&headers),
            "generic cache headers must not be flagged as anycast CDN edges"
        );
        for name in ["cf-ray", "x-amz-cf-id", "x-fastly-request-id"] {
            let mut h = reqwest::header::HeaderMap::new();
            h.insert(
                reqwest::header::HeaderName::from_static(name),
                "test-val".parse().unwrap(),
            );
            assert!(
                has_cdn_edge_header(&h),
                "expected {name} to be recognized as an anycast CDN edge header"
            );
        }

        let server = LocalHttpServer::start(|path| {
            let base = RouteResponse::Chunked {
                chunk_size: 4096,
                chunks: 2,
                delay: Duration::from_millis(2),
                header_delay: Duration::ZERO,
            };
            match path {
                "/cf" => RouteResponse::WithHeaders {
                    headers: vec![("CF-Ray", "123456-IAD")],
                    inner: Box::new(base),
                },
                "/cf-front" => RouteResponse::WithHeaders {
                    headers: vec![("X-Amz-Cf-Id", "abc123==")],
                    inner: Box::new(base),
                },
                "/fastly" => RouteResponse::WithHeaders {
                    headers: vec![("X-Fastly-Request-Id", "req-999")],
                    inner: Box::new(base),
                },
                "/varnish" => RouteResponse::WithHeaders {
                    headers: vec![("Via", "1.1 varnish"), ("X-Cache", "HIT")],
                    inner: Box::new(base),
                },
                _ => base,
            }
        });

        let client = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()
            .unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(4));
        let cfg = Arc::new(test_config());

        for (path, expected_cdn) in [
            ("/cf", true),
            ("/cf-front", true),
            ("/fastly", true),
            ("/varnish", false),
            ("/plain", false),
        ] {
            let (tx_progress, _rx_progress) = mpsc::channel();
            let mirror = make_mirror(&server.url(path), Some("DE"));
            let res = runtime
                .block_on(test_single_mirror(
                    mirror,
                    client.clone(),
                    Arc::clone(&cfg),
                    Arc::clone(&semaphore),
                    tx_progress,
                ))
                .unwrap();
            assert_eq!(
                res.is_cdn_edge, expected_cdn,
                "unexpected is_cdn_edge for route {path}"
            );
        }

        let _ = server.stop();
    }

    #[test]
    fn select_stage2_seeds_excludes_cdn_edge_results_unless_all_are_cdn() {
        let mk = |cc: &str, speed_bytes: usize, conn_ms: u64, is_cdn_edge: bool| {
            SpeedTestResult::new(
                make_mirror(&format!("http://{cc}.example/0"), Some(cc)),
                speed_bytes,
                Duration::from_secs(1),
                Duration::from_millis(conn_ms),
                is_cdn_edge,
            )
        };

        // >4 non-CDN countries + fast CDN-only country (IN) + country with fast CDN primary & slow non-CDN fallback (SE).
        let mixed = vec![
            mk("IN", 900_000, 1, true),
            mk("SE", 800_000, 2, true),
            mk("SE", 5_000, 150, false),
            mk("DE", 100_000, 10, false),
            mk("NL", 90_000, 20, false),
            mk("PL", 80_000, 30, false),
            mk("CZ", 70_000, 40, false),
            mk("BR", 10_000, 200, false),
        ];
        let (seeds, origins) = select_stage2_seeds(&mixed);
        let seed_codes: Vec<&str> = seeds.iter().map(|c| c.code.as_str()).collect();
        let origin_codes: Vec<&str> = origins.iter().map(|c| c.code.as_str()).collect();
        assert_eq!(seed_codes, vec!["DE", "NL", "PL", "CZ"]);
        assert_eq!(origin_codes, vec!["DE", "NL"]);

        // All-CDN Stage 1 results fall back to all labeled Stage 1 results instead of returning empty.
        let all_cdn = vec![
            mk("IN", 900_000, 5, true),
            mk("IN", 500_000, 8, true),
            mk("SE", 700_000, 10, true),
        ];
        let (seeds, origins) = select_stage2_seeds(&all_cdn);
        let seed_codes: Vec<&str> = seeds.iter().map(|c| c.code.as_str()).collect();
        let origin_codes: Vec<&str> = origins.iter().map(|c| c.code.as_str()).collect();
        assert_eq!(seed_codes, vec!["IN", "SE"]);
        assert_eq!(origin_codes, vec!["IN", "SE"]);
    }

    #[test]
    fn stage1_cdn_primary_probes_distinct_host_fallback_and_excludes_cdn_from_stage2_seeding() {
        let server = LocalHttpServer::start(|path| match path {
            // Super-fast CDN primary for IN (will win overall #1 and Stage 3 re-test).
            "/in-cdn" => RouteResponse::WithHeaders {
                headers: vec![("CF-Ray", "999999-IAD")],
                inner: Box::new(RouteResponse::Chunked {
                    chunk_size: 65_536,
                    chunks: 6,
                    delay: Duration::from_millis(1),
                    header_delay: Duration::ZERO,
                }),
            },
            // Slow distinct-host non-CDN fallback for IN.
            "/in-local1" => RouteResponse::Chunked {
                chunk_size: 2048,
                chunks: 3,
                delay: Duration::from_millis(30),
                header_delay: Duration::from_millis(80),
            },
            // Fast CDN primary for SE (same-host second path /se-samehost must NOT be probed).
            "/se-cdn" => RouteResponse::WithHeaders {
                headers: vec![("X-Amz-Cf-Id", "se-edge-1")],
                inner: Box::new(RouteResponse::Chunked {
                    chunk_size: 32_768,
                    chunks: 4,
                    delay: Duration::from_millis(2),
                    header_delay: Duration::ZERO,
                }),
            },
            // Fast CDN-only country JP.
            "/jp-cdn" => RouteResponse::WithHeaders {
                headers: vec![("X-Fastly-Request-Id", "jp-edge-1")],
                inner: Box::new(RouteResponse::Chunked {
                    chunk_size: 32_768,
                    chunks: 4,
                    delay: Duration::from_millis(2),
                    header_delay: Duration::ZERO,
                }),
            },
            // Fast non-CDN countries DE, NL, PL, CZ.
            _ => RouteResponse::Chunked {
                chunk_size: 16_384,
                chunks: 4,
                delay: Duration::from_millis(3),
                header_delay: Duration::ZERO,
            },
        });
        let addr = server.addr();
        let port = addr.port();

        let hosts = [
            "de1.example",
            "de2.example",
            "nl1.example",
            "nl2.example",
            "pl1.example",
            "pl2.example",
            "cz1.example",
            "cz2.example",
            "in-cdn.example",
            "in-local1.example",
            "in-local2.example",
            "se-cdn.example",
            "jp-cdn.example",
        ];
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0);
        for host in hosts {
            builder = builder.resolve(host, addr);
        }
        let client = builder.build().unwrap();

        let mut cfg = test_config();
        cfg.country_neighbors_per_country = 0;
        cfg.country_test_mirrors_per_country = 1;
        cfg.top_mirrors_number_to_retest = 1;
        cfg.min_bytes_per_mirror = 1024;
        cfg.min_per_mirror = 10;
        cfg.max_per_mirror = 250;
        cfg.concurrency = 8;

        let mirrors = vec![
            make_mirror(&format!("http://de1.example:{port}/de1"), Some("DE")),
            make_mirror(&format!("http://de2.example:{port}/de2"), Some("DE")),
            make_mirror(&format!("http://nl1.example:{port}/nl1"), Some("NL")),
            make_mirror(&format!("http://nl2.example:{port}/nl2"), Some("NL")),
            make_mirror(&format!("http://pl1.example:{port}/pl1"), Some("PL")),
            make_mirror(&format!("http://pl2.example:{port}/pl2"), Some("PL")),
            make_mirror(&format!("http://cz1.example:{port}/cz1"), Some("CZ")),
            make_mirror(&format!("http://cz2.example:{port}/cz2"), Some("CZ")),
            make_mirror(&format!("http://in-cdn.example:{port}/in-cdn"), Some("IN")),
            make_mirror(
                &format!("http://in-local1.example:{port}/in-local1"),
                Some("IN"),
            ),
            make_mirror(
                &format!("http://in-local2.example:{port}/in-local2"),
                Some("IN"),
            ),
            // SE: both mirrors share se-cdn.example -> CDN primary must NOT probe same-host fallback.
            make_mirror(&format!("http://se-cdn.example:{port}/se-cdn"), Some("SE")),
            make_mirror(
                &format!("http://se-cdn.example:{port}/se-samehost"),
                Some("SE"),
            ),
            make_mirror(&format!("http://jp-cdn.example:{port}/jp-cdn"), Some("JP")),
        ];

        let (tx_progress, rx_progress) = mpsc::channel();
        let (tx_results, rx_results) = mpsc::channel();
        test_speed_by_countries_with_client(mirrors, Arc::new(cfg), client, tx_progress, tx_results);

        let progress: Vec<String> = rx_progress.into_iter().collect();
        let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
        let stats = server.stop();

        // 7 distinct countries succeeded (even though IN produced 2 Stage 1 results -> 8 Stage 1 results total).
        assert!(
            progress.iter().any(|l| l == "STAGE 1: 7/7 COUNTRIES SUCCEEDED"),
            "expected distinct country count 7/7, got {progress:?}"
        );
        // IN's distinct-host fallback ran once in Stage 1; SE's same-host path did NOT run.
        assert_eq!(stats.hits.get("/in-local1").copied(), Some(1));
        assert_eq!(stats.hits.get("/se-samehost").copied().unwrap_or(0), 0);

        // Stage 2 deepened only the 4 non-CDN countries (DE, NL, PL, CZ), not IN or SE.
        for path in ["/de2", "/nl2", "/pl2", "/cz2"] {
            assert_eq!(
                stats.hits.get(path).copied(),
                Some(1),
                "expected Stage 2 deepening for {path}, hits={:?}",
                stats.hits
            );
        }
        assert_eq!(
            stats.hits.get("/in-local2").copied().unwrap_or(0),
            0,
            "IN must not be deepened in Stage 2 after CDN primary exclusion, hits={:?}",
            stats.hits
        );

        // Super-fast CDN primary (/in-cdn) remained in the pool, was re-tested in Stage 3, and won #1.
        assert_eq!(
            stats.hits.get("/in-cdn").copied(),
            Some(2),
            "expected /in-cdn to be tested in Stage 1 and re-tested in Stage 3, hits={:?}",
            stats.hits
        );
        assert_eq!(results[0].item.url.path(), "/in-cdn");
        assert!(results[0].is_cdn_edge);
        // 8 Stage 1 results + 4 Stage 2 results = 12 total results (Stage 3 re-tests /in-cdn in place).
        assert_eq!(results.len(), 12);
    }

    #[test]
    fn stage2_skips_waf_blocked_and_duplicate_multi_country_parents_while_preserving_fallback_and_neighbor_slots()
    {
        // Part 1: Direct unit check on take_stage2_mirrors deferral & early-stop suffix order.
        {
            let mut counts = HashMap::new();
            counts.insert("blocked.example".to_string(), 3);
            counts.insert("shared.example".to_string(), 2);
            counts.insert("single.example".to_string(), 1);
            let blocked = HashSet::from([
                "blocked.example".to_string(),
                "single.example".to_string(), // count == 1 must NOT be blocked
            ]);
            let mut seen = HashSet::new();
            let mut q = VecDeque::from(vec![
                make_mirror("http://a.blocked.example/b1", Some("DE")),
                make_mirror("http://a.shared.example/s1", Some("DE")),
                make_mirror("http://b.shared.example/s2", Some("DE")),
                make_mirror("http://a.single.example/ok1", Some("DE")),
                make_mirror("http://local.example/suffix", Some("DE")),
            ]);
            let taken = take_stage2_mirrors(&mut q, 2, &counts, &blocked, &mut seen);
            let taken_paths: Vec<&str> = taken.iter().map(|m| m.url.path()).collect();
            let remaining_paths: Vec<&str> = q.iter().map(|m| m.url.path()).collect();
            assert_eq!(taken_paths, vec!["/s1", "/ok1"]);
            assert_eq!(remaining_paths, vec!["/b1", "/s2", "/suffix"]);
        }

        // Part 2: End-to-end HTTP test verifying Stage 1 403/429 multi-country blocking,
        // single-country 403/429 non-blocking, Stage 2 multi-country dedup, and neighbor slot preservation.
        {
            let server = LocalHttpServer::start(|path| match path {
                "/sa-429" | "/de-429" => RouteResponse::Fixed {
                    status: 429,
                    body: b"rate limited".to_vec(),
                    keep_alive: false,
                    chunk_delay: None,
                },
                "/au-403" | "/de-403" | "/single-403" => RouteResponse::Fixed {
                    status: 403,
                    body: b"forbidden".to_vec(),
                    keep_alive: false,
                    chunk_delay: None,
                },
                "/dk-fail1" | "/dk-fail2" | "/nl-fail1" | "/nl-fail2" => RouteResponse::Fixed {
                    status: 503,
                    body: b"down".to_vec(),
                    keep_alive: false,
                    chunk_delay: None,
                },
                _ => RouteResponse::Chunked {
                    chunk_size: 4096,
                    chunks: 2,
                    delay: Duration::from_millis(2),
                    header_delay: Duration::ZERO,
                },
            });
            let addr = server.addr();
            let port = addr.port();

            let hosts = [
                "sa.blocked429.example",
                "de.blocked429.example",
                "au.blocked403.example",
                "de.blocked403.example",
                "de.shared.example",
                "dk.shared.example",
                "a.deonly.example",
                "b.deonly.example",
                "c.deonly.example",
                "dk1.example",
                "dk2.example",
                "nl1.example",
                "nl2.example",
                "nl3.example",
            ];
            let mut builder = reqwest::Client::builder()
                .no_proxy()
                .pool_max_idle_per_host(0);
            for host in hosts {
                builder = builder.resolve(host, addr);
            }
            let client = builder.build().unwrap();

            let mut cfg = test_config();
            cfg.country_neighbors_per_country = 1;
            cfg.country_test_mirrors_per_country = 2;
            cfg.top_mirrors_number_to_retest = 0;
            cfg.min_bytes_per_mirror = 1024;
            cfg.min_per_mirror = 10;
            cfg.max_per_mirror = 200;
            cfg.concurrency = 6;

            // blocked429 (SA, DE), blocked403 (AU, DE), and shared (DE, DK) all have country_count=2,
            // so in DE's pre-sorted queue both /de-429 and /de-403 precede /de-shared and must be
            // popped and deferred before /de-shared is taken.
            let mirrors = vec![
                // SA & AU trigger Stage 1 429 and 403 on multi-country parent domains.
                make_mirror(
                    &format!("http://sa.blocked429.example:{port}/sa-429"),
                    Some("SA"),
                ),
                make_mirror(
                    &format!("http://au.blocked403.example:{port}/au-403"),
                    Some("AU"),
                ),
                // DE: primary (a.deonly.example, count=1) returns 403; fallback (b.deonly.example) succeeds ->
                // single-country parent deonly.example MUST NOT be blocked in Stage 2 (c.deonly.example runs).
                make_mirror(
                    &format!("http://a.deonly.example:{port}/single-403"),
                    Some("DE"),
                ),
                make_mirror(
                    &format!("http://b.deonly.example:{port}/de-ok1"),
                    Some("DE"),
                ),
                make_mirror(
                    &format!("http://c.deonly.example:{port}/de-ok2"),
                    Some("DE"),
                ),
                make_mirror(
                    &format!("http://de.blocked429.example:{port}/de-429"),
                    Some("DE"),
                ),
                make_mirror(
                    &format!("http://de.blocked403.example:{port}/de-403"),
                    Some("DE"),
                ),
                make_mirror(
                    &format!("http://de.shared.example:{port}/de-shared"),
                    Some("DE"),
                ),
                // DK (higher-ranked neighbor of DE): Stage 1 fails both local hosts, leaving only
                // dk.shared.example (already queued by DE -> DK yields 0 and must not consume neighbor slot).
                make_mirror(&format!("http://dk1.example:{port}/dk-fail1"), Some("DK")),
                make_mirror(&format!("http://dk2.example:{port}/dk-fail2"), Some("DK")),
                make_mirror(
                    &format!("http://dk.shared.example:{port}/dk-shared"),
                    Some("DK"),
                ),
                // NL (lower-ranked neighbor of DE): Stage 1 fails both, leaving /nl-ok to claim the neighbor slot.
                make_mirror(&format!("http://nl1.example:{port}/nl-fail1"), Some("NL")),
                make_mirror(&format!("http://nl2.example:{port}/nl-fail2"), Some("NL")),
                make_mirror(&format!("http://nl3.example:{port}/nl-ok"), Some("NL")),
            ];

            // Verify preconditions: DE -> DK strictly outscores DE -> NL, and DE's queue orders
            // /de-429 and /de-403 ahead of /de-shared.
            {
                let (pre_map, _, _, _) = prepare_country_queues(mirrors.clone(), &cfg);
                let de = Country::from_str("DE").unwrap();
                let dk_link = de.links.iter().find(|l| l.code == "DK").unwrap();
                let nl_link = de.links.iter().find(|l| l.code == "NL").unwrap();
                assert!(
                    rate_country_link(&pre_map, dk_link) > rate_country_link(&pre_map, nl_link),
                    "expected DE -> DK to outscore DE -> NL so DK is evaluated first"
                );
                let de_paths: Vec<&str> = pre_map[de]
                    .untested
                    .iter()
                    .map(|m| m.url.path())
                    .collect();
                assert_eq!(
                    de_paths,
                    vec![
                        "/single-403",
                        "/de-ok1",
                        "/de-ok2",
                        "/de-429",
                        "/de-403",
                        "/de-shared",
                    ]
                );
            }

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries_with_client(
                mirrors,
                Arc::new(cfg),
                client,
                tx_progress,
                tx_results,
            );

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
            let stats = server.stop();

            // DE deepened c.deonly.example (/de-ok2) and /de-shared, skipping both /de-429 and /de-403.
            assert_eq!(stats.hits.get("/de-ok2").copied(), Some(1));
            assert_eq!(stats.hits.get("/de-shared").copied(), Some(1));
            assert_eq!(stats.hits.get("/de-429").copied().unwrap_or(0), 0);
            assert_eq!(stats.hits.get("/de-403").copied().unwrap_or(0), 0);

            // DK yielded 0 Stage 2 mirrors (dk-shared deduped) and did not consume NL's slot.
            assert_eq!(stats.hits.get("/dk-shared").copied().unwrap_or(0), 0);
            assert_eq!(stats.hits.get("/nl-ok").copied(), Some(1));
            assert!(
                progress
                    .iter()
                    .any(|l| l == "STAGE 2: DEEPENING DE + NEIGHBORS: NL"),
                "expected NL neighbor after DK deferred all mirrors, got {progress:?}"
            );
            assert_eq!(results.len(), 4);
        }

        // Part 3: Deferred multi-country mirrors remain available when low-yield fallback triggers.
        {
            let server = LocalHttpServer::start(|_| RouteResponse::Chunked {
                chunk_size: 4096,
                chunks: 2,
                delay: Duration::from_millis(2),
                header_delay: Duration::ZERO,
            });
            let addr = server.addr();
            let port = addr.port();

            let client = reqwest::Client::builder()
                .no_proxy()
                .pool_max_idle_per_host(0)
                .resolve("de1.example", addr)
                .resolve("nl1.example", addr)
                .resolve("de.shared.example", addr)
                .resolve("nl.shared.example", addr)
                .build()
                .unwrap();

            let mut cfg = test_config();
            cfg.country_neighbors_per_country = 0;
            cfg.country_test_mirrors_per_country = 1;
            // Require 4 results -> Stage 1 (2) + Stage 2 (1, since nl.shared is deferred) = 3 < 4 ->
            // low-yield fallback must recover deferred /nl-shared.
            cfg.top_mirrors_number_to_retest = 4;
            cfg.min_bytes_per_mirror = 1024;
            cfg.min_per_mirror = 10;
            cfg.max_per_mirror = 200;
            cfg.concurrency = 4;

            let mirrors = vec![
                make_mirror(&format!("http://de1.example:{port}/de1"), Some("DE")),
                make_mirror(
                    &format!("http://de.shared.example:{port}/de-shared"),
                    Some("DE"),
                ),
                make_mirror(&format!("http://nl1.example:{port}/nl1"), Some("NL")),
                make_mirror(
                    &format!("http://nl.shared.example:{port}/nl-shared"),
                    Some("NL"),
                ),
            ];

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries_with_client(
                mirrors,
                Arc::new(cfg),
                client,
                tx_progress,
                tx_results,
            );

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
            let stats = server.stop();

            assert!(
                progress
                    .iter()
                    .any(|l| l == "STAGE 2 YIELDED TOO FEW MIRRORS (3), TESTING REMAINING LABELED MIRRORS"),
                "expected low-yield fallback to recover deferred mirror, got {progress:?}"
            );
            assert!(stats.hits.get("/nl-shared").copied().unwrap_or(0) >= 1);
            assert_eq!(results.len(), 4);
        }
    }

    #[test]
    fn max_bytes_per_mirror_sends_range_and_accepts_206_responses() {
        let server = LocalHttpServer::start(|path| match path {
            "/large" => RouteResponse::RangeAware {
                body: vec![b'a'; 262_144],
            },
            "/small" => RouteResponse::RangeAware {
                body: vec![b'b'; 16_384],
            },
            other => panic!("unexpected path: {other}"),
        });

        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(2));

        // File larger than cap, with min == max boundary.
        let mut large_cfg = test_config();
        large_cfg.min_bytes_per_mirror = 32_768;
        large_cfg.max_bytes_per_mirror = 32_768;
        large_cfg.max_per_mirror = 1000;
        large_cfg.eps_checks = 0;

        let (tx, _rx) = mpsc::channel();
        let large_res = runtime
            .block_on(test_single_mirror(
                make_mirror(&server.url("/large"), Some("US")),
                client.clone(),
                Arc::new(large_cfg),
                Arc::clone(&semaphore),
                tx,
            ))
            .expect("206 response matching max_bytes_per_mirror == min_bytes_per_mirror must succeed");
        let large_bytes = (large_res.speed * large_res.elapsed.as_secs_f64()).round() as usize;
        assert_eq!(large_bytes, 32_768);

        // File smaller than cap but >= min_bytes_per_mirror still succeeds with 206.
        let mut small_cfg = test_config();
        small_cfg.min_bytes_per_mirror = 4_096;
        small_cfg.max_bytes_per_mirror = 32_768;
        small_cfg.max_per_mirror = 1000;
        small_cfg.eps_checks = 0;

        let (tx, _rx) = mpsc::channel();
        let small_res = runtime
            .block_on(test_single_mirror(
                make_mirror(&server.url("/small"), Some("DE")),
                client.clone(),
                Arc::new(small_cfg),
                Arc::clone(&semaphore),
                tx,
            ))
            .expect("206 response for file smaller than cap must succeed");
        let small_bytes = (small_res.speed * small_res.elapsed.as_secs_f64()).round() as usize;
        assert_eq!(small_bytes, 16_384);

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        let stats = server.stop();

        assert_eq!(
            stats.range_headers,
            vec![
                ("/large".to_string(), Some("bytes=0-32767".to_string())),
                ("/small".to_string(), Some("bytes=0-32767".to_string())),
            ]
        );
    }

    #[test]
    fn max_bytes_per_mirror_enforces_client_cutoff_immediately_when_server_ignores_range() {
        let server = LocalHttpServer::start(|path| match path {
            "/truncated-at-cap" => RouteResponse::Truncated {
                declared_len: 200_000,
                body: vec![b'x'; 80_000],
            },
            "/burst-then-stall" => RouteResponse::BurstThenStall {
                declared_len: 500_000,
                burst: vec![b'y'; 80_000],
                stall: Duration::from_millis(400),
            },
            other => panic!("unexpected path: {other}"),
        });

        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(2));

        let mut cfg = test_config();
        cfg.min_bytes_per_mirror = 70_000;
        cfg.max_bytes_per_mirror = 80_000;
        cfg.max_per_mirror = 1000;
        cfg.eps_checks = 0;
        let cfg = Arc::new(cfg);

        // Any extra `response.chunk().await` after reaching 80,000 bytes would hit
        // premature EOF (Content-Length: 200000) and fail with DownloadError.
        let (tx, _rx) = mpsc::channel();
        let trunc_res = runtime
            .block_on(test_single_mirror(
                make_mirror(&server.url("/truncated-at-cap"), Some("US")),
                client.clone(),
                Arc::clone(&cfg),
                Arc::clone(&semaphore),
                tx,
            ))
            .expect("must stop immediately at bytes_downloaded == max_bytes_per_mirror without reading further");
        let trunc_bytes = (trunc_res.speed * trunc_res.elapsed.as_secs_f64()).round() as usize;
        assert_eq!(trunc_bytes, 80_000);

        // Must also stop immediately on a 200 OK stream without waiting out a stall or max_per_mirror.
        let (tx, _rx) = mpsc::channel();
        let burst_res = runtime
            .block_on(test_single_mirror(
                make_mirror(&server.url("/burst-then-stall"), Some("DE")),
                client.clone(),
                Arc::clone(&cfg),
                Arc::clone(&semaphore),
                tx,
            ))
            .expect("must stop immediately when burst reaches max_bytes_per_mirror");
        let burst_bytes = (burst_res.speed * burst_res.elapsed.as_secs_f64()).round() as usize;
        assert_eq!(burst_bytes, 80_000);
        assert!(
            burst_res.elapsed < Duration::from_millis(250),
            "byte cap must exit before the 400ms stall / 1000ms max_per_mirror, got {:?}",
            burst_res.elapsed
        );

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        let stats = server.stop();

        assert_eq!(
            stats.range_headers,
            vec![
                (
                    "/truncated-at-cap".to_string(),
                    Some("bytes=0-79999".to_string())
                ),
                (
                    "/burst-then-stall".to_string(),
                    Some("bytes=0-79999".to_string())
                ),
            ]
        );
    }

    #[test]
    fn max_bytes_per_mirror_zero_disables_range_and_byte_cap() {
        let server = LocalHttpServer::start(|_| RouteResponse::RangeAware {
            body: vec![b'z'; 131_072],
        });

        let mut cfg = test_config();
        cfg.min_bytes_per_mirror = 1_024;
        cfg.max_bytes_per_mirror = 0;
        cfg.max_per_mirror = 1000;
        cfg.eps_checks = 0;

        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(2));

        let (tx, _rx) = mpsc::channel();
        let res = runtime
            .block_on(test_single_mirror(
                make_mirror(&server.url("/unlimited"), Some("NL")),
                client.clone(),
                Arc::new(cfg),
                semaphore,
                tx,
            ))
            .expect("unlimited mode must succeed");
        let bytes = (res.speed * res.elapsed.as_secs_f64()).round() as usize;
        assert_eq!(bytes, 131_072);

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        let stats = server.stop();

        assert_eq!(stats.range_headers, vec![("/unlimited".to_string(), None)]);
    }

    #[test]
    fn max_bytes_per_mirror_still_enforces_min_bytes_floor() {
        let server = LocalHttpServer::start(|_| RouteResponse::RangeAware {
            body: vec![b's'; 10_000],
        });

        let mut cfg = test_config();
        cfg.min_bytes_per_mirror = 20_000;
        cfg.max_bytes_per_mirror = 80_000;
        cfg.max_per_mirror = 1000;
        cfg.eps_checks = 0;

        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(2));

        let (tx, _rx) = mpsc::channel();
        let res = runtime.block_on(test_single_mirror(
            make_mirror(&server.url("/too-small"), Some("FR")),
            client.clone(),
            Arc::new(cfg),
            semaphore,
            tx,
        ));
        assert!(
            matches!(res, Err(SpeedTestError::TooFewBytesDownloadedError)),
            "expected TooFewBytesDownloadedError when 206 body is smaller than min_bytes_per_mirror, got {res:?}"
        );

        drop(client);
        runtime.shutdown_timeout(Duration::from_secs(1));
        let stats = server.stop();
        assert_eq!(
            stats.range_headers,
            vec![("/too-small".to_string(), Some("bytes=0-79999".to_string()))]
        );
    }
}
