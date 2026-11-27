extern crate byte_unit;
extern crate reqwest;
use crate::config::{Config, speed_test_client};
use crate::countries::{Country, CountryCode, LinkTo, LinkType};
use crate::mirror::Mirror;
use byte_unit::{Byte, UnitType};
use futures::future::join_all;
use itertools::Itertools;
use reqwest::Error as ReqwestError;
use std::cmp;
use std::collections::{HashMap, HashSet};
use std::convert::From;
use std::fmt;
use std::fmt::Debug;
use std::sync::mpsc::Sender;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use tokio::runtime::Runtime;
use tokio::sync::Semaphore;

pub struct SpeedTestResult {
    pub elapsed: Duration,
    pub speed: f64,
    pub connection_time: Duration,
    pub item: Mirror,
}
impl SpeedTestResult {
    pub fn new(
        item: Mirror,
        bytes_downloaded: usize,
        elapsed: Duration,
        connection_time: Duration,
    ) -> SpeedTestResult {
        SpeedTestResult {
            item,
            elapsed,
            connection_time,
            speed: bytes_downloaded as f64 / elapsed.as_secs_f64(),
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
    HttpStatusError(u16),
    TooFewBytesDownloadedError,
}
impl From<ReqwestError> for SpeedTestError {
    fn from(error: ReqwestError) -> Self {
        SpeedTestError::ReqwestError(format!("{:?}", error))
    }
}

#[derive(Debug)]
enum RateStrategy {
    HubsFirst,
    DistanceFirst,
}

async fn test_single_mirror(
    mirror: Mirror,
    client: reqwest::Client,
    config: Arc<Config>,
    semaphore: Arc<Semaphore>,
    tx_progress: Sender<String>,
) -> Result<SpeedTestResult, SpeedTestError> {
    let mut bytes_downloaded: usize = 0;

    let _permit = semaphore.acquire().await;

    let started_connecting = Instant::now();
    let response = client
        .get(mirror.url_to_test.as_str())
        .timeout(Duration::from_millis(config.per_mirror_timeout))
        .send()
        .await;
    let mut response = match response {
        Ok(r) => r,
        Err(e) => {
            tx_progress
                .send(format!(
                    "{}FAILED TO CONNECT TO {}",
                    mirror
                        .country
                        .map(|c| format!("[{}] ", c.code))
                        .unwrap_or_default(),
                    mirror.url_to_test.as_str(),
                ))
                .unwrap();
            return Err(e.into());
        }
    };
    let status = response.status();
    if !status.is_success() {
        tx_progress
            .send(format!(
                "{}FAILED TO FETCH (HTTP {}) {}",
                mirror
                    .country
                    .map(|c| format!("[{}] ", c.code))
                    .unwrap_or_default(),
                status.as_u16(),
                mirror.url_to_test.as_str(),
            ))
            .unwrap();
        return Err(SpeedTestError::HttpStatusError(status.as_u16()));
    }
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
                Duration::from_secs_f64(0.0)
            } else {
                max_per_mirror_duration - total_download_time
            }
        };
        let chunk = match tokio::time::timeout(remaining, response.chunk()).await {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) | Err(_) => break,
            Ok(Err(e)) => {
                drop(_permit);
                tx_progress
                    .send(format!(
                        "{}FAILED TO DOWNLOAD {}",
                        mirror
                            .country
                            .map(|c| format!("[{}] ", c.code))
                            .unwrap_or_default(),
                        mirror.url_to_test.as_str(),
                    ))
                    .unwrap();
                return Err(e.into());
            }
        };
        let chunk_size = chunk.len();
        bytes_downloaded += chunk_size;

        now = Instant::now();
        let chunk_speed = chunk_size as f64 / now.duration_since(prev_ts).as_secs_f64();
        prev_ts = now;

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
        let total_download_time = now.duration_since(started_ts);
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

            if std_deviation / mean <= config.eps || total_download_time >= max_per_mirror_duration
            {
                break;
            }
        }
    }
    drop(_permit);

    let elapsed = prev_ts.duration_since(started_ts);
    if bytes_downloaded < config.min_bytes_per_mirror
        || bytes_downloaded == 0
        || elapsed.is_zero()
        || !(bytes_downloaded as f64 / elapsed.as_secs_f64()).is_finite()
    {
        tx_progress
            .send(format!("TOO FEW BYTES LOADED {}", mirror.url.as_str()))
            .unwrap();
        return Err(SpeedTestError::TooFewBytesDownloadedError);
    }

    let speed_test_result = SpeedTestResult::new(mirror, bytes_downloaded, elapsed, connection_time);

    tx_progress
        .send(format!("{:?}", speed_test_result))
        .unwrap();

    Ok(speed_test_result)
}

fn test_mirrors<T: IntoIterator<Item = Mirror>>(
    mirrors: T,
    client: &reqwest::Client,
    config: Arc<Config>,
    runtime: &Runtime,
    semaphore: Arc<Semaphore>,
    tx_progress: mpsc::Sender<String>,
) -> SpeedTestResults {
    let mut handles = Vec::new();
    for mirror in mirrors.into_iter() {
        handles.push(runtime.spawn(test_single_mirror(
            mirror,
            client.clone(),
            Arc::clone(&config),
            Arc::clone(&semaphore),
            mpsc::Sender::clone(&tx_progress),
        )));
    }

    runtime
        .block_on(join_all(handles))
        .into_iter()
        .filter_map(|r| r.ok())
        .filter_map(|r| {
            // // USEFUL FOR DEBUGGING
            // if let Err(e) = r.as_ref() {
            //     println!("DEBUG => {:#?}", e);
            // }
            r.ok()
        })
        .collect()
}

fn rate_country_link<T>(
    map: &HashMap<&Country, Vec<T>>,
    link: &LinkTo,
    strategy: &RateStrategy,
) -> f64 {
    let country = Country::from_str(link.code.as_str()).unwrap();
    let mirrors_count = map.get(country).map_or(0, Vec::len);
    let mirrors_weight = (mirrors_count as f64).ln_1p();
    match strategy {
        RateStrategy::HubsFirst => {
            let international_sub_neighbors = country
                .links
                .iter()
                .filter(|l| l.link_type == LinkType::Submarine)
                .count();
            (country.internet_exchanges_number as f64 + 2.0 * international_sub_neighbors as f64)
                * mirrors_weight
        }
        RateStrategy::DistanceFirst => (1.0 / link.distance as f64) * 15000.0 * mirrors_weight,
    }
}

fn take_untested_mirrors(
    country: &'static Country,
    count: usize,
    map: &HashMap<&'static Country, Vec<Mirror>>,
    cursors: &mut HashMap<CountryCode, usize>,
) -> Vec<Mirror> {
    let Some(mirrors) = map.get(country) else {
        return Vec::new();
    };
    let cursor = cursors.entry(country.code).or_insert(0);
    let end = (*cursor).saturating_add(count).min(mirrors.len());
    if *cursor >= end {
        return Vec::new();
    }
    let taken = mirrors[*cursor..end].to_vec();
    *cursor = end;
    taken
}

fn select_deepening_countries(
    results: &[SpeedTestResult],
    map: &HashMap<&'static Country, Vec<Mirror>>,
    cursors: &HashMap<CountryCode, usize>,
    max_countries: usize,
) -> Vec<&'static Country> {
    if max_countries == 0 {
        return Vec::new();
    }
    let has_untested = |c: &'static Country| {
        cursors.get(&c.code).copied().unwrap_or(0) < map.get(c).map_or(0, Vec::len)
    };

    let mut selected: Vec<&'static Country> = Vec::with_capacity(max_countries);

    if let Some(country) = results
        .iter()
        .filter_map(|r| r.item.country)
        .find(|&c| has_untested(c))
    {
        selected.push(country);
    } else {
        return selected;
    }

    if selected.len() < max_countries {
        if let Some(country) = results
            .iter()
            .filter_map(|r| {
                r.item
                    .country
                    .filter(|&c| has_untested(c))
                    .map(|c| (c, r.connection_time))
            })
            .min_by_key(|&(_, conn_time)| conn_time)
            .map(|(c, _)| c)
        {
            if !selected.contains(&country) {
                selected.push(country);
            }
        }
    }

    for country in results
        .iter()
        .filter_map(|r| r.item.country)
        .filter(|&c| has_untested(c))
    {
        if selected.len() >= max_countries {
            break;
        }
        if !selected.contains(&country) {
            selected.push(country);
        }
    }

    selected
}

fn record_jump_winners(
    results: &mut [SpeedTestResult],
    explored_countries: &HashSet<CountryCode>,
    countries_to_check: &mut Vec<&'static Country>,
    latest_top_connection_times: &mut Vec<Duration>,
    latest_top_speeds: &mut Vec<f64>,
    tx_progress: &mpsc::Sender<String>,
) {
    if results.is_empty() {
        return;
    }

    results.sort_unstable_by_key(|a| a.connection_time);
    let best_conn = &results[0];
    let best_conn_country = best_conn.item.country.unwrap();
    latest_top_connection_times.push(best_conn.connection_time);
    if !explored_countries.contains(&best_conn_country.code) {
        tx_progress
            .send(format!(
                "    TOP NEIGHBOR - CONNECTION TIME: {} - {}",
                best_conn_country.code,
                best_conn.fmt_connection_time(),
            ))
            .unwrap();
        if !countries_to_check.contains(&best_conn_country) {
            countries_to_check.push(best_conn_country);
        }
    } else {
        tx_progress
            .send(format!(
                "    TOP CONNECTION TIME: {} - {}",
                best_conn_country.code,
                best_conn.fmt_connection_time(),
            ))
            .unwrap();
        if let Some(top_neighbor) = results
            .iter()
            .skip(1)
            .find(|r| !explored_countries.contains(&r.item.country.unwrap().code))
        {
            let top_country = top_neighbor.item.country.unwrap();
            tx_progress
                .send(format!(
                    "    TOP NEIGHBOR - CONNECTION TIME: {} - {}",
                    top_country.code,
                    top_neighbor.fmt_connection_time(),
                ))
                .unwrap();
            if !countries_to_check.contains(&top_country) {
                countries_to_check.push(top_country);
            }
        }
    }

    results.sort_unstable_by(|a, b| b.speed.total_cmp(&a.speed));
    let best_speed = &results[0];
    let best_speed_country = best_speed.item.country.unwrap();
    latest_top_speeds.push(best_speed.speed);
    if !explored_countries.contains(&best_speed_country.code) {
        tx_progress
            .send(format!(
                "    TOP NEIGHBOR - SPEED: {} - {}",
                best_speed_country.code,
                best_speed.fmt_speed(),
            ))
            .unwrap();
        if !countries_to_check.contains(&best_speed_country) {
            countries_to_check.push(best_speed_country);
        }
    } else {
        tx_progress
            .send(format!(
                "    TOP SPEED: {} - {}",
                best_speed_country.code,
                best_speed.fmt_speed(),
            ))
            .unwrap();
        if let Some(top_neighbor) = results
            .iter()
            .skip(1)
            .find(|r| !explored_countries.contains(&r.item.country.unwrap().code))
        {
            let top_country = top_neighbor.item.country.unwrap();
            tx_progress
                .send(format!(
                    "    TOP NEIGHBOR - SPEED: {} - {}",
                    top_country.code,
                    top_neighbor.fmt_speed(),
                ))
                .unwrap();
            if !countries_to_check.contains(&top_country) {
                countries_to_check.push(top_country);
            }
        }
    }
}

pub fn test_speed_by_countries(
    mirrors: Vec<Mirror>,
    config: Arc<Config>,
    tx_progress: mpsc::Sender<String>,
    tx_results: mpsc::Sender<SpeedTestResults>,
) {
    let mut map: HashMap<&'static Country, Vec<Mirror>> = HashMap::with_capacity(mirrors.len());
    let mut unlabeled_mirrors: Vec<Mirror> = Vec::new();
    for mirror in mirrors.into_iter() {
        match mirror.country {
            Some(country) => {
                map.entry(country).or_default().push(mirror);
            }
            None => {
                unlabeled_mirrors.push(mirror);
            }
        }
    }
    let labeled_mirrors_total: usize = map.values().map(Vec::len).sum();

    let client = match speed_test_client() {
        Ok(client) => client,
        Err(e) => {
            tx_progress
                .send(format!("FAILED TO BUILD HTTP CLIENT: {}", e))
                .unwrap();
            return;
        }
    };

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let semaphore = Arc::new(tokio::sync::Semaphore::new(config.concurrency));

    let mut countries_to_check: Vec<&'static Country> = Vec::new();
    let mut speed_test_results: Vec<SpeedTestResult> = Vec::new();
    let mut country_cursors: HashMap<CountryCode, usize> = HashMap::new();
    let mut visited_countries: HashSet<CountryCode> = HashSet::new();
    let mut explored_countries: HashSet<CountryCode> = HashSet::new();
    let mut jumps_number: usize = 0;

    let country = match Country::from_str(&config.entry_country) {
        Some(country) => country,
        None => {
            tx_progress
                .send("UNKNOWN entry_country, falling back to US".to_string())
                .unwrap();
            Country::from_str("US").unwrap()
        }
    };
    countries_to_check.push(country);

    let mut latest_top_speeds: Vec<f64> = Vec::with_capacity(config.max_jumps);
    let mut latest_top_connection_times: Vec<Duration> = Vec::with_capacity(config.max_jumps);

    while !countries_to_check.is_empty() {
        tx_progress
            .send(format!("JUMP #{}", jumps_number + 1))
            .unwrap();
        let current_countries = countries_to_check;
        countries_to_check = Vec::new();

        let mut mirrors_to_check: Vec<Mirror> = Vec::new();
        for country in current_countries {
            let explored = explored_countries.contains(&country.code);
            let visited = visited_countries.contains(&country.code);
            if !explored {
                tx_progress
                    .send(format!("EXPLORING {}", country.code))
                    .unwrap();
                explored_countries.insert(country.code);
            }
            if !visited {
                tx_progress
                    .send(format!("VISITED {}", country.code))
                    .unwrap();
                visited_countries.insert(country.code);
                mirrors_to_check.extend(take_untested_mirrors(
                    country,
                    config.country_test_mirrors_per_country,
                    &map,
                    &mut country_cursors,
                ));
            }

            let links: Vec<&LinkTo> = if !explored {
                country
                    .links
                    .iter()
                    .filter(|link| !config.is_country_excluded(link.code.as_str()))
                    .collect()
            } else {
                Vec::new()
            };

            for strategy in [RateStrategy::DistanceFirst, RateStrategy::HubsFirst]
                .iter()
                .take(3_usize.saturating_sub(jumps_number).max(1))
                .rev()
            {
                let mut scored_links: Vec<(&LinkTo, f64)> = links
                    .iter()
                    .map(|&link| (link, rate_country_link(&map, link, strategy)))
                    .collect();
                scored_links.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));

                let mut neighbors_added = 0;
                for (link, _) in scored_links {
                    if neighbors_added >= config.country_neighbors_per_country {
                        break;
                    }
                    if visited_countries.contains(&link.code) {
                        continue;
                    }
                    let Some(neighbor) = Country::from_str(link.code.as_str()) else {
                        continue;
                    };
                    visited_countries.insert(neighbor.code);
                    let taken = take_untested_mirrors(
                        neighbor,
                        config.country_test_mirrors_per_country,
                        &map,
                        &mut country_cursors,
                    );
                    if !taken.is_empty() {
                        tx_progress
                            .send(format!(
                                "    + NEIGHBOR {} (by {:?})",
                                link.code, strategy
                            ))
                            .unwrap();
                        mirrors_to_check.extend(taken);
                        neighbors_added += 1;
                    }
                }
            }
        }

        let mut results = test_mirrors(
            mirrors_to_check,
            &client,
            Arc::clone(&config),
            &runtime,
            Arc::clone(&semaphore),
            mpsc::Sender::clone(&tx_progress),
        );
        jumps_number += 1;

        if results.is_empty() {
            tx_progress.send("BLANK ITERATION".to_string()).unwrap();
            break;
        }

        record_jump_winners(
            &mut results,
            &explored_countries,
            &mut countries_to_check,
            &mut latest_top_connection_times,
            &mut latest_top_speeds,
            &tx_progress,
        );

        speed_test_results = speed_test_results
            .into_iter()
            .merge_by(results, |a, b| a.speed > b.speed)
            .collect();

        if jumps_number == config.max_jumps {
            break;
        }

        // === EARLY STOP CHECKS ===
        let connection_time_checks = 2;
        let speed_checks = 3;
        let speed_check_sensitivity = 1.2;
        let connection_time_check_sensitivity = 1.5;
        // BY CONNECTION TIME
        let connection_times_state: Vec<bool> = latest_top_connection_times
            .iter()
            .rev()
            .zip(latest_top_connection_times.iter().rev().skip(1))
            .map(|(next, prev)| {
                next.as_secs_f64() > prev.as_secs_f64() * connection_time_check_sensitivity
            })
            .take(connection_time_checks)
            .collect();
        if connection_times_state.len() == connection_time_checks
            && connection_times_state.iter().all(|b| *b)
        {
            tx_progress
                .send("CONNECTION TIMES ARE GETTING WORSE, STOPPING".to_string())
                .unwrap();
            break;
        }

        // BY SPEED
        let speeds_state: Vec<bool> = latest_top_speeds
            .iter()
            .rev()
            .zip(latest_top_speeds.iter().rev().skip(1))
            .map(|(next, prev)| *next * speed_check_sensitivity < *prev)
            .take(speed_checks)
            .collect();
        if speeds_state.len() == speed_checks && speeds_state.iter().all(|b| *b) {
            tx_progress
                .send("SPEEDS ARE GETTING WORSE, STOPPING".to_string())
                .unwrap();
            break;
        }

        tx_progress.send(String::new()).unwrap();
    }

    let deepening_countries =
        select_deepening_countries(&speed_test_results, &map, &country_cursors, 2);
    let deepen_per_country = config
        .top_mirrors_number_to_retest
        .max(config.country_test_mirrors_per_country);
    let mut deepening_mirrors: Vec<Mirror> = Vec::new();
    let mut deepened_codes: Vec<&str> = Vec::new();
    for country in deepening_countries {
        let taken = take_untested_mirrors(
            country,
            deepen_per_country,
            &map,
            &mut country_cursors,
        );
        if !taken.is_empty() {
            deepened_codes.push(country.code.as_str());
            deepening_mirrors.extend(taken);
        }
    }
    if !deepening_mirrors.is_empty() {
        tx_progress
            .send(format!(
                "DEEPENING TOP COUNTRIES: {}",
                deepened_codes.join(", ")
            ))
            .unwrap();
        let mut results = test_mirrors(
            deepening_mirrors,
            &client,
            Arc::clone(&config),
            &runtime,
            Arc::clone(&semaphore),
            mpsc::Sender::clone(&tx_progress),
        );
        results.sort_unstable_by(|a, b| b.speed.total_cmp(&a.speed));
        speed_test_results = speed_test_results
            .into_iter()
            .merge_by(results, |a, b| a.speed > b.speed)
            .collect();
    }

    let jump_target = cmp::min(
        labeled_mirrors_total,
        config
            .max_jumps
            .saturating_mul(config.country_test_mirrors_per_country)
            .saturating_mul(config.country_neighbors_per_country),
    );
    let min_expected = (jump_target as f64 * 0.7).ceil() as usize;
    if speed_test_results.len() < min_expected {
        let mut remaining_untested: Vec<Mirror> = Vec::new();
        for (country, mirrors) in map {
            let cursor = country_cursors.get(&country.code).copied().unwrap_or(0);
            remaining_untested.extend(mirrors.into_iter().skip(cursor));
        }
        if !remaining_untested.is_empty() {
            tx_progress
                .send(format!(
                    "COUNTRY JUMPING YIELDED TOO FEW MIRRORS ({}), ADDING OTHERS TO UNLABELED",
                    speed_test_results.len()
                ))
                .unwrap();
            unlabeled_mirrors.append(&mut remaining_untested);
        }
    }

    if !unlabeled_mirrors.is_empty() {
        tx_progress.send("\n".to_string()).unwrap();
        tx_progress
            .send("TESTING UNLABELED MIRRORS".to_string())
            .unwrap();

        let semaphore_for_unlabeled = Arc::new(tokio::sync::Semaphore::new(
            config.concurrency_for_unlabeled,
        ));
        let mut results = test_mirrors(
            unlabeled_mirrors,
            &client,
            Arc::clone(&config),
            &runtime,
            Arc::clone(&semaphore_for_unlabeled),
            mpsc::Sender::clone(&tx_progress),
        );

        results.sort_unstable_by(|a, b| b.speed.total_cmp(&a.speed));
        speed_test_results = speed_test_results
            .into_iter()
            .merge_by(results, |a, b| a.speed > b.speed)
            .collect();
    }

    tx_progress.send("\n".to_string()).unwrap();
    if speed_test_results.is_empty() {
        tx_progress
            .send("NO RESULTS TO RE-TEST".to_string())
            .unwrap();
    } else {
        tx_progress
            .send("RE-TESTING TOP MIRRORS".to_string())
            .unwrap();

        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let mut other_results = speed_test_results.split_off(cmp::min(
            config.top_mirrors_number_to_retest,
            speed_test_results.len(),
        ));
        let top_mirrors = speed_test_results.into_iter().map(|result| result.item);

        let mut top_mirror_results = test_mirrors(
            top_mirrors,
            &client,
            config,
            &runtime,
            Arc::clone(&semaphore),
            mpsc::Sender::clone(&tx_progress),
        );
        top_mirror_results.sort_by(|a, b| b.speed.total_cmp(&a.speed));
        top_mirror_results.append(&mut other_results);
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
    use std::net::{TcpListener, TcpStream};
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
            eps: 0.0625,
            eps_checks: 40,
            concurrency: 8,
            concurrency_for_unlabeled: 8,
            max_jumps: 7,
            entry_country: "US".to_string(),
            exclude_countries: None,
            include_countries: None,
            country_neighbors_per_country: 3,
            country_test_mirrors_per_country: 2,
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
        Chunked {
            chunk_size: usize,
            chunks: usize,
            delay: Duration,
        },
    }

    struct ServerStats {
        connections: usize,
        max_requests_per_connection: usize,
        hits: HashMap<String, usize>,
    }

    struct LocalHttpServer {
        base_url: String,
        stop: Arc<AtomicBool>,
        connections: Arc<AtomicUsize>,
        max_requests_per_connection: Arc<AtomicUsize>,
        hits: Arc<Mutex<HashMap<String, usize>>>,
        handle: JoinHandle<()>,
    }

    impl LocalHttpServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str) -> RouteResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base_url = format!("http://{}", listener.local_addr().unwrap());
            let stop = Arc::new(AtomicBool::new(false));
            let connections = Arc::new(AtomicUsize::new(0));
            let max_requests_per_connection = Arc::new(AtomicUsize::new(0));
            let hits = Arc::new(Mutex::new(HashMap::new()));
            let handler = Arc::new(handler);

            let stop_flag = Arc::clone(&stop);
            let conn_counter = Arc::clone(&connections);
            let max_reqs_counter = Arc::clone(&max_requests_per_connection);
            let hit_map = Arc::clone(&hits);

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
                    let worker_hits = Arc::clone(&hit_map);
                    let worker_handler = Arc::clone(&handler);
                    workers.push(thread::spawn(move || {
                        handle_connection(
                            stream,
                            worker_stop,
                            worker_max_reqs,
                            worker_hits,
                            worker_handler,
                        );
                    }));
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });

            Self {
                base_url,
                stop,
                connections,
                max_requests_per_connection,
                hits,
                handle,
            }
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
                hits: self.hits.lock().unwrap().clone(),
            }
        }
    }

    fn read_http_path(stream: &mut TcpStream, stop: &AtomicBool) -> Option<String> {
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
        let first_line = header_str.lines().next()?;
        let path = first_line.split_whitespace().nth(1)?;
        Some(path.to_string())
    }

    fn handle_connection<F>(
        mut stream: TcpStream,
        stop: Arc<AtomicBool>,
        max_reqs_per_conn: Arc<AtomicUsize>,
        hits: Arc<Mutex<HashMap<String, usize>>>,
        handler: Arc<F>,
    ) where
        F: Fn(&str) -> RouteResponse + Send + Sync,
    {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));

        let mut reqs_on_conn: usize = 0;
        while !stop.load(Ordering::SeqCst) {
            let Some(path) = read_http_path(&mut stream, &stop) else {
                break;
            };
            reqs_on_conn += 1;
            max_reqs_per_conn.fetch_max(reqs_on_conn, Ordering::SeqCst);
            *hits.lock().unwrap().entry(path.clone()).or_insert(0) += 1;

            match handler(&path) {
                RouteResponse::Fixed {
                    status,
                    body,
                    keep_alive,
                    chunk_delay,
                } => {
                    let conn_header = if keep_alive { "keep-alive" } else { "close" };
                    let header = if status == 204 {
                        format!(
                            "HTTP/1.1 204 No Content\r\nConnection: {conn_header}\r\n\r\n"
                        )
                    } else {
                        format!(
                            "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: {conn_header}\r\n\r\n",
                            body.len()
                        )
                    };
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
                    let _ = stream.write_all(&body);
                    let _ = stream.flush();
                    break;
                }
                RouteResponse::Chunked {
                    chunk_size,
                    chunks,
                    delay,
                } => {
                    let total = chunk_size * chunks;
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                    );
                    if stream.write_all(header.as_bytes()).is_err() {
                        break;
                    }
                    let chunk = vec![b'a'; chunk_size];
                    for i in 0..chunks {
                        if stop.load(Ordering::SeqCst)
                            || stream.write_all(&chunk).is_err()
                            || stream.flush().is_err()
                        {
                            break;
                        }
                        if i + 1 < chunks && !delay.is_zero() {
                            thread::sleep(delay);
                        }
                    }
                    break;
                }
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
        let config = Arc::new(cfg);
        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(4));

        for (path, expected_status) in [("/404", 404_u16), ("/503", 503_u16)] {
            let (tx, rx) = mpsc::channel();
            let mirror = make_mirror(&server.url(path), Some("US"));
            let res = runtime.block_on(test_single_mirror(
                mirror,
                client.clone(),
                Arc::clone(&config),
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
        let config = Arc::new(cfg);
        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(4));

        for path in ["/204", "/empty-200"] {
            let (tx, rx) = mpsc::channel();
            let mirror = make_mirror(&server.url(path), Some("US"));
            let res = runtime.block_on(test_single_mirror(
                mirror,
                client.clone(),
                Arc::clone(&config),
                Arc::clone(&semaphore),
                tx,
            ));
            assert!(
                matches!(res, Err(SpeedTestError::TooFewBytesDownloadedError)),
                "expected TooFewBytesDownloadedError for {path}, got {res:?}"
            );
            let logs: Vec<String> = rx.try_iter().collect();
            assert!(
                logs.iter().any(|l| l.contains("TOO FEW BYTES LOADED")),
                "expected TOO FEW BYTES LOADED log for {path}, got {logs:?}"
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
        let config = Arc::new(cfg);
        let client = speed_test_client().unwrap();
        let runtime = Runtime::new().unwrap();
        let semaphore = Arc::new(Semaphore::new(4));

        let (tx, rx) = mpsc::channel();
        let mirror = make_mirror(&server.url("/truncated"), Some("US"));
        let res = runtime.block_on(test_single_mirror(
            mirror,
            client.clone(),
            config,
            semaphore,
            tx,
        ));
        assert!(
            matches!(res, Err(SpeedTestError::ReqwestError(_))),
            "expected ReqwestError on truncated 200 body, got {res:?}"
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
        let config = Arc::new(cfg);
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
                    Arc::clone(&config),
                    Arc::clone(&semaphore),
                    tx,
                )
                .await;
                assert!(res.is_ok(), "control request failed: {res:?}");
                if i == 0 {
                    // Yield so Hyper's connection task parks the idle socket before request 2.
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
                    Arc::clone(&config),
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
    fn rate_country_link_rebalanced() {
        // Zero mirrors always scores 0.0 for both strategies.
        let empty_map: HashMap<&Country, Vec<()>> = HashMap::new();
        let de = Country::from_str("DE").unwrap();
        let nl_link = de
            .links
            .iter()
            .find(|l| l.code == "NL" && l.link_type == LinkType::Submarine)
            .expect("DE -> NL submarine link should exist");
        let in_link = de
            .links
            .iter()
            .find(|l| l.code == "IN" && l.link_type == LinkType::Terrestrial)
            .expect("DE -> IN terrestrial link should exist");

        assert_eq!(
            rate_country_link(&empty_map, nl_link, &RateStrategy::HubsFirst),
            0.0
        );
        assert_eq!(
            rate_country_link(&empty_map, nl_link, &RateStrategy::DistanceFirst),
            0.0
        );

        // HubsFirst: all 6 major hubs outrank domestic-cable archipelagos (ID, NO) at equal mirror counts.
        let hubs = ["DE", "NL", "UK", "FR", "JP", "SG"];
        let archipelagos = ["ID", "NO"];
        let mut equal_map: HashMap<&Country, Vec<()>> = HashMap::new();
        for code in hubs.iter().chain(archipelagos.iter()) {
            let c = Country::from_str(code).unwrap();
            equal_map.insert(c, vec![(); 10]);
        }
        let hub_score = |code: &str| {
            let link = LinkTo {
                code: CountryCode::new([code.as_bytes()[0], code.as_bytes()[1]]),
                distance: 1000.0,
                link_type: LinkType::Submarine,
            };
            rate_country_link(&equal_map, &link, &RateStrategy::HubsFirst)
        };
        for hub in hubs {
            for arch in archipelagos {
                assert!(
                    hub_score(hub) > hub_score(arch),
                    "expected {hub} ({}) > {arch} ({})",
                    hub_score(hub),
                    hub_score(arch)
                );
            }
        }

        // DistanceFirst: close neighbor with 2 mirrors beats far country with 120 mirrors,
        // including mixed link types: DE -> NL (Submarine, 2) vs DE -> IN (Terrestrial, 120).
        let mut mixed_map: HashMap<&Country, Vec<()>> = HashMap::new();
        mixed_map.insert(Country::from_str("NL").unwrap(), vec![(); 2]);
        mixed_map.insert(Country::from_str("IN").unwrap(), vec![(); 120]);
        let nl_score = rate_country_link(&mixed_map, nl_link, &RateStrategy::DistanceFirst);
        let in_score = rate_country_link(&mixed_map, in_link, &RateStrategy::DistanceFirst);
        assert!(
            nl_score > in_score,
            "expected DE -> NL (Submarine, 2 mirrors: {nl_score}) > DE -> IN (Terrestrial, 120 mirrors: {in_score})"
        );
    }

    #[test]
    fn deepens_winning_country_past_initial_two_mirrors() {
        let server = LocalHttpServer::start(|path| {
            if path == "/m4" {
                // Fast mirror: 64 KB over 2ms (~32 MB/s)
                RouteResponse::Chunked {
                    chunk_size: 32_768,
                    chunks: 2,
                    delay: Duration::from_millis(2),
                }
            } else {
                // Slow mirrors: 2 KB over ~60ms (~33 KB/s)
                RouteResponse::Chunked {
                    chunk_size: 512,
                    chunks: 4,
                    delay: Duration::from_millis(20),
                }
            }
        });

        let mut cfg = test_config();
        cfg.entry_country = "US".to_string();
        cfg.country_test_mirrors_per_country = 2;
        cfg.top_mirrors_number_to_retest = 3;
        cfg.min_bytes_per_mirror = 1024;
        cfg.min_per_mirror = 20;
        cfg.max_per_mirror = 120;
        let config = Arc::new(cfg);

        let paths = ["/m1", "/m2", "/m3", "/m4", "/m5"];
        let mirrors: Vec<Mirror> = paths
            .iter()
            .map(|p| make_mirror(&server.url(p), Some("US")))
            .collect();

        let (tx_progress, rx_progress) = mpsc::channel();
        let (tx_results, rx_results) = mpsc::channel();
        test_speed_by_countries(mirrors, config, tx_progress, tx_results);

        let progress: Vec<String> = rx_progress.into_iter().collect();
        let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
        let hits = server.stop().hits;

        assert!(
            progress
                .iter()
                .any(|l| l.contains("DEEPENING TOP COUNTRIES: US")),
            "expected deepening log, got {progress:?}"
        );
        assert!(
            !progress
                .iter()
                .any(|l| l.contains("COUNTRY JUMPING YIELDED TOO FEW MIRRORS")),
            "unexpected fallback log: {progress:?}"
        );
        assert!(
            !progress
                .iter()
                .any(|l| l.contains("TESTING UNLABELED MIRRORS")),
            "unexpected unlabeled test log: {progress:?}"
        );
        assert_eq!(results.len(), 5);
        assert_eq!(
            results[0].item.url.path(),
            "/m4",
            "expected /m4 to win #1 after deepening and re-test, got {:?}",
            results
                .iter()
                .map(|r| (r.item.url.path(), r.speed))
                .collect::<Vec<_>>()
        );

        // Each of the 5 mirrors is probed once during exploration+deepening,
        // and the top 3 mirrors are probed once more during sequential re-test.
        let mut once_count = 0;
        let mut twice_count = 0;
        for p in paths {
            match hits.get(p).copied().unwrap_or(0) {
                1 => once_count += 1,
                2 => twice_count += 1,
                other => panic!("mirror {p} had unexpected probe count {other} (hits={hits:?})"),
            }
        }
        assert_eq!(hits.get("/m4").copied(), Some(2));
        assert_eq!(twice_count, 3);
        assert_eq!(once_count, 2);
    }

    #[test]
    fn deepening_skips_exhausted_top_country() {
        let us = Country::from_str("US").unwrap();
        let de = Country::from_str("DE").unwrap();
        let nl = Country::from_str("NL").unwrap();

        let mk_mirrors = |cc: &str, count: usize| -> Vec<Mirror> {
            (0..count)
                .map(|i| make_mirror(&format!("http://{cc}.example/{i}"), Some(cc)))
                .collect()
        };

        let mut map: HashMap<&'static Country, Vec<Mirror>> = HashMap::new();
        map.insert(us, mk_mirrors("US", 2));
        map.insert(de, mk_mirrors("DE", 5));
        map.insert(nl, mk_mirrors("NL", 5));

        let mut cursors: HashMap<CountryCode, usize> = HashMap::new();
        cursors.insert(us.code, 2); // exhausted
        cursors.insert(de.code, 2); // 3 untested remaining
        cursors.insert(nl.code, 2); // 3 untested remaining

        let mk_res = |cc: &str, speed_bytes: usize, conn_ms: u64| {
            SpeedTestResult::new(
                make_mirror(&format!("http://{cc}.example/0"), Some(cc)),
                speed_bytes,
                Duration::from_secs(1),
                Duration::from_millis(conn_ms),
            )
        };

        // US is #1 by speed & conn time, but exhausted; DE is #2 by speed, NL has lowest eligible conn time.
        let results = vec![
            mk_res("US", 10_000_000, 5),
            mk_res("DE", 5_000_000, 30),
            mk_res("NL", 2_000_000, 10),
        ];
        assert_eq!(
            select_deepening_countries(&results, &map, &cursors, 2),
            vec![de, nl]
        );

        // When DE is both fastest and lowest-latency among eligible countries, slot 2 falls back to NL by speed.
        let results_same_winner = vec![
            mk_res("US", 10_000_000, 5),
            mk_res("DE", 5_000_000, 10),
            mk_res("NL", 2_000_000, 30),
        ];
        assert_eq!(
            select_deepening_countries(&results_same_winner, &map, &cursors, 2),
            vec![de, nl]
        );

        // When only DE has remaining untested mirrors, only DE is returned.
        cursors.insert(nl.code, 5);
        assert_eq!(
            select_deepening_countries(&results, &map, &cursors, 2),
            vec![de]
        );
    }

    #[test]
    fn fallback_threshold_handles_singleton_partial_and_exhausted_sets() {
        // (a) Singleton unreachable labeled mirror (PL with 1 mirror, US entry) triggers fallback (min_expected == 1).
        {
            let server = LocalHttpServer::start(|_| RouteResponse::Chunked {
                chunk_size: 4096,
                chunks: 2,
                delay: Duration::from_millis(2),
            });
            let mut cfg = test_config();
            cfg.entry_country = "US".to_string();
            cfg.top_mirrors_number_to_retest = 1;
            let mirrors = vec![make_mirror(&server.url("/pl1"), Some("PL"))];

            let (tx_progress, rx_progress) = mpsc::channel();
            let (tx_results, rx_results) = mpsc::channel();
            test_speed_by_countries(mirrors, Arc::new(cfg), tx_progress, tx_results);

            let progress: Vec<String> = rx_progress.into_iter().collect();
            let results: SpeedTestResults = rx_results.into_iter().flatten().collect();
            let hits = server.stop().hits;

            assert!(
                progress.iter().any(|l| l.contains(
                    "COUNTRY JUMPING YIELDED TOO FEW MIRRORS (0), ADDING OTHERS TO UNLABELED"
                )),
                "singleton unreachable mirror should trigger fallback, got {progress:?}"
            );
            assert!(
                progress
                    .iter()
                    .any(|l| l.contains("TESTING UNLABELED MIRRORS")),
                "expected unlabeled test pass for singleton mirror, got {progress:?}"
            );
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].item.url.path(), "/pl1");
            assert_eq!(hits.get("/pl1").copied(), Some(2)); // 1 unlabeled + 1 re-test
        }

        // (b) 10 mirrors with 7 usable results (2 jump + 5 deepening) and 3 untested remaining
        // does NOT trigger fallback because 7 >= ceil(10 * 0.7) = 7.
        {
            let server = LocalHttpServer::start(|_| RouteResponse::Chunked {
                chunk_size: 4096,
                chunks: 2,
                delay: Duration::from_millis(2),
            });
            let mut cfg = test_config();
            cfg.entry_country = "US".to_string();
            cfg.country_test_mirrors_per_country = 2;
            cfg.top_mirrors_number_to_retest = 5;
            cfg.max_jumps = 7;
            cfg.country_neighbors_per_country = 3;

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
                    .any(|l| l.contains("COUNTRY JUMPING YIELDED TOO FEW MIRRORS")),
                "7 usable of 10 should not trigger fallback, got {progress:?}"
            );
            assert!(
                !progress
                    .iter()
                    .any(|l| l.contains("TESTING UNLABELED MIRRORS")),
                "unexpected unlabeled pass: {progress:?}"
            );
            assert_eq!(results.len(), 7);
            for untested in ["/m8", "/m9", "/m10"] {
                assert_eq!(
                    hits.get(untested).copied().unwrap_or(0),
                    0,
                    "expected {untested} to remain untested"
                );
            }
        }

        // (c) Exhausted mirror set with <70% usable results (0 untested remaining)
        // does NOT log "ADDING OTHERS TO UNLABELED".
        {
            let server = LocalHttpServer::start(|path| {
                if matches!(path, "/m1" | "/m2") {
                    RouteResponse::Chunked {
                        chunk_size: 4096,
                        chunks: 2,
                        delay: Duration::from_millis(2),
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
            cfg.entry_country = "US".to_string();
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
                    .any(|l| l.contains("ADDING OTHERS TO UNLABELED")),
                "exhausted mirror set must not log ADDING OTHERS TO UNLABELED, got {progress:?}"
            );
            assert!(
                !progress
                    .iter()
                    .any(|l| l.contains("TESTING UNLABELED MIRRORS")),
                "exhausted mirror set must not run unlabeled pass, got {progress:?}"
            );
            assert_eq!(results.len(), 2);
        }
    }

    #[test]
    fn deduplicates_frontier_and_records_one_metric_per_jump() {
        let us = Country::from_str("US").unwrap();
        let ca = Country::from_str("CA").unwrap();
        let de = Country::from_str("DE").unwrap();

        let mk_res = |cc: &str, speed_bytes: usize, conn_ms: u64| {
            SpeedTestResult::new(
                make_mirror(&format!("http://{cc}.example/0"), Some(cc)),
                speed_bytes,
                Duration::from_secs(1),
                Duration::from_millis(conn_ms),
            )
        };

        let mut explored = HashSet::new();
        explored.insert(us.code);

        // Case 1: One unexplored neighbor (CA) wins both lowest connection time and highest speed.
        {
            let mut results = vec![
                mk_res("US", 1_000_000, 50),
                mk_res("CA", 10_000_000, 10),
                mk_res("DE", 3_000_000, 30),
            ];
            let mut countries_to_check = Vec::new();
            let mut latest_conn = Vec::new();
            let mut latest_speeds = Vec::new();
            let (tx, _rx) = mpsc::channel();

            record_jump_winners(
                &mut results,
                &explored,
                &mut countries_to_check,
                &mut latest_conn,
                &mut latest_speeds,
                &tx,
            );

            assert_eq!(countries_to_check, vec![ca]);
            assert_eq!(latest_conn, vec![Duration::from_millis(10)]);
            assert_eq!(latest_speeds, vec![10_000_000.0]);
        }

        // Case 2: Already-explored country (US) is #1 in both speed and connection time,
        // while unexplored neighbor (CA) is #2. Must record exactly ONE metric per jump and dedup frontier.
        {
            let mut results = vec![
                mk_res("US", 20_000_000, 5),
                mk_res("CA", 10_000_000, 15),
                mk_res("DE", 3_000_000, 30),
            ];
            let mut countries_to_check = Vec::new();
            let mut latest_conn = Vec::new();
            let mut latest_speeds = Vec::new();
            let (tx, rx) = mpsc::channel();

            record_jump_winners(
                &mut results,
                &explored,
                &mut countries_to_check,
                &mut latest_conn,
                &mut latest_speeds,
                &tx,
            );

            assert_eq!(countries_to_check, vec![ca]);
            assert_eq!(latest_conn, vec![Duration::from_millis(5)]);
            assert_eq!(latest_speeds, vec![20_000_000.0]);

            let logs: Vec<String> = rx.try_iter().collect();
            assert!(logs.iter().any(|l| l.contains("TOP CONNECTION TIME: US")));
            assert!(
                logs.iter()
                    .any(|l| l.contains("TOP NEIGHBOR - CONNECTION TIME: CA"))
            );
            assert!(logs.iter().any(|l| l.contains("TOP SPEED: US")));
            assert!(logs.iter().any(|l| l.contains("TOP NEIGHBOR - SPEED: CA")));
        }

        // Case 3: Distinct unexplored neighbors win connection time (CA) vs speed (DE).
        {
            let mut results = vec![
                mk_res("US", 2_000_000, 50),
                mk_res("CA", 5_000_000, 10),
                mk_res("DE", 15_000_000, 30),
            ];
            let mut countries_to_check = Vec::new();
            let mut latest_conn = Vec::new();
            let mut latest_speeds = Vec::new();
            let (tx, _rx) = mpsc::channel();

            record_jump_winners(
                &mut results,
                &explored,
                &mut countries_to_check,
                &mut latest_conn,
                &mut latest_speeds,
                &tx,
            );

            assert_eq!(countries_to_check, vec![ca, de]);
            assert_eq!(latest_conn, vec![Duration::from_millis(10)]);
            assert_eq!(latest_speeds, vec![15_000_000.0]);
        }
    }
}
