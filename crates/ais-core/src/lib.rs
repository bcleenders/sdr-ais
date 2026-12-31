//! Shared AIS decoding, filtering and vessel-state logic.
//!
//! This crate is deliberately free of I/O and hardware dependencies so that it
//! can be compiled into the sandboxed guest (static musl, no USB, no network
//! stack) as well as into the local development CLI.

use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use rs162::decode::ais::Message;
use serde::{Deserialize, Serialize};

/// Sample rate the host captures at. 288 kHz is the only rate in the RTL-SDR's
/// low window that divides exactly to the demodulator's 96 kHz, so the sample
/// rate adapter does no upsampling.
pub const AIS_SAMPLE_RATE: u32 = 288_000;

#[derive(Clone, Serialize, Deserialize)]
pub struct PositionData {
    pub timestamp: String,
    pub channel: char,
    pub mmsi: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lat: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lon: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed_kn: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub course_deg: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heading: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nav_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ship_name: Option<String>,
    pub signal_level: f32,
}

pub fn extract_position(
    decoded: &Message,
    timestamp: f64,
    channel: char,
    signal_level: f32,
) -> Option<PositionData> {
    let ts = DateTime::<Utc>::from_timestamp(timestamp as i64, 0)?
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();

    match decoded {
        Message::PositionReport1(r)
        | Message::PositionReport2(r)
        | Message::PositionReport3(r) => Some(PositionData {
            timestamp: ts,
            channel,
            mmsi: r.mmsi,
            lat: r.latitude,
            lon: r.longitude,
            speed_kn: r.speed,
            course_deg: r.course,
            heading: r.heading,
            nav_status: Some(format!("{:?}", r.status)),
            ship_name: None,
            signal_level,
        }),

        Message::ClassBPositionReport(r) => Some(PositionData {
            timestamp: ts,
            channel,
            mmsi: r.mmsi,
            lat: r.latitude,
            lon: r.longitude,
            speed_kn: r.speed,
            course_deg: r.course,
            heading: r.heading,
            nav_status: None,
            ship_name: None,
            signal_level,
        }),

        Message::ExtendedClassBPositionReport(r) => Some(PositionData {
            timestamp: ts,
            channel,
            mmsi: r.mmsi,
            lat: r.latitude,
            lon: r.longitude,
            speed_kn: r.speed,
            course_deg: r.course,
            heading: r.heading,
            nav_status: None,
            ship_name: Some(r.shipname.trim().to_string()),
            signal_level,
        }),

        Message::LongRangeAisBroadcastMessage(r) => Some(PositionData {
            timestamp: ts,
            channel,
            mmsi: r.mmsi,
            lat: r.latitude,
            lon: r.longitude,
            speed_kn: r.speed.map(|s| s as f32),
            course_deg: r.course.map(|c| c as f32),
            heading: None,
            nav_status: Some(format!("{:?}", r.status)),
            ship_name: None,
            signal_level,
        }),

        Message::SarAircraftPositionReport(r) => Some(PositionData {
            timestamp: ts,
            channel,
            mmsi: r.mmsi,
            lat: r.latitude,
            lon: r.longitude,
            speed_kn: r.speed.map(|s| s as f32),
            course_deg: r.course,
            heading: None,
            nav_status: None,
            ship_name: None,
            signal_level,
        }),

        _ => None,
    }
}

pub fn format_human(p: &PositionData) -> String {
    let lat = p
        .lat
        .map(|v| {
            let (abs, dir) = if v >= 0.0 { (v, 'N') } else { (-v, 'S') };
            format!("{abs:8.4}{dir}")
        })
        .unwrap_or_else(|| "   N/A   ".to_string());

    let lon = p
        .lon
        .map(|v| {
            let (abs, dir) = if v >= 0.0 { (v, 'E') } else { (-v, 'W') };
            format!("{abs:9.4}{dir}")
        })
        .unwrap_or_else(|| "    N/A    ".to_string());

    let speed = p
        .speed_kn
        .map(|s| format!("{s:5.1}kn"))
        .unwrap_or_else(|| "    N/A".to_string());

    let course = p
        .course_deg
        .map(|c| format!("{c:5.1}\u{00b0}"))
        .unwrap_or_else(|| "   N/A".to_string());

    let hdg = p.heading.map(|h| format!("hdg:{h:3}")).unwrap_or_default();

    let status = p.nav_status.as_deref().unwrap_or("");

    let name = p
        .ship_name
        .as_ref()
        .map(|n| format!(" [{n}]"))
        .unwrap_or_default();

    format!(
        "{ts} | CH-{ch} | MMSI {mmsi:>9} | {lat} {lon} | {speed} {course} {hdg} | {status}{name}",
        ts = p.timestamp,
        ch = p.channel,
        mmsi = p.mmsi,
    )
}

/// Rejects reports whose position is implausibly far from the running median of
/// recently received positions. AIS is received off-air, so a corrupted frame
/// that still passes CRC can carry a wild lat/lon.
pub struct OutlierFilter {
    lats: VecDeque<f64>,
    lons: VecDeque<f64>,
    median_lat: Option<f64>,
    median_lon: Option<f64>,
}

impl Default for OutlierFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl OutlierFilter {
    pub fn new() -> Self {
        Self {
            lats: VecDeque::new(),
            lons: VecDeque::new(),
            median_lat: None,
            median_lon: None,
        }
    }

    pub fn is_valid(&mut self, pos: &PositionData) -> bool {
        let (lat, lon) = match (pos.lat, pos.lon) {
            (Some(lat), Some(lon)) => (lat, lon),
            _ => return false,
        };

        if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return false;
        }

        if let (Some(med_lat), Some(med_lon)) = (self.median_lat, self.median_lon) {
            if (lat - med_lat).abs() > 0.5 || (lon - med_lon).abs() > 0.5 {
                return false;
            }
        }

        const WINDOW: usize = 200;
        if self.lats.len() >= WINDOW {
            self.lats.pop_front();
            self.lons.pop_front();
        }
        self.lats.push_back(lat);
        self.lons.push_back(lon);

        if self.lats.len() >= 20 {
            let mut sorted_lats: Vec<f64> = self.lats.iter().copied().collect();
            let mut sorted_lons: Vec<f64> = self.lons.iter().copied().collect();
            sorted_lats.sort_by(|a, b| a.partial_cmp(b).unwrap());
            sorted_lons.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let mid = sorted_lats.len() / 2;
            self.median_lat = Some(sorted_lats[mid]);
            self.median_lon = Some(sorted_lons[mid]);
        }

        true
    }
}

/// Most recent position per vessel, so a newly connected client can render
/// immediately instead of waiting for each ship's next transmission.
///
/// Bounded: a hostile or malfunctioning transmitter cannot grow this without
/// limit, since inserting past `MAX_VESSELS` evicts the least recently heard.
pub struct VesselTable {
    vessels: HashMap<u32, (PositionData, u64)>,
    seq: u64,
}

impl Default for VesselTable {
    fn default() -> Self {
        Self::new()
    }
}

impl VesselTable {
    /// Amsterdam sees a few hundred vessels; 4096 is generous headroom while
    /// still bounding the snapshot response to a few hundred kilobytes.
    pub const MAX_VESSELS: usize = 4096;

    pub fn new() -> Self {
        Self {
            vessels: HashMap::new(),
            seq: 0,
        }
    }

    pub fn insert(&mut self, pos: PositionData) {
        self.seq += 1;
        if self.vessels.len() >= Self::MAX_VESSELS && !self.vessels.contains_key(&pos.mmsi) {
            if let Some(&oldest) = self
                .vessels
                .iter()
                .min_by_key(|(_, (_, seq))| *seq)
                .map(|(mmsi, _)| mmsi)
            {
                self.vessels.remove(&oldest);
            }
        }
        self.vessels.insert(pos.mmsi, (pos, self.seq));
    }

    pub fn snapshot(&self) -> Vec<PositionData> {
        self.vessels.values().map(|(p, _)| p.clone()).collect()
    }

    /// Every tracked vessel's most recent position, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = &PositionData> {
        self.vessels.values().map(|(p, _)| p)
    }

    /// The `n` most recently heard vessels, most recent first. Metrics export
    /// uses this to cap the number of per-vessel series in one scrape.
    pub fn most_recent(&self, n: usize) -> Vec<PositionData> {
        let mut recent: Vec<_> = self.vessels.values().collect();
        recent.sort_by_key(|(_, seq)| std::cmp::Reverse(*seq));
        recent
            .into_iter()
            .take(n)
            .map(|(pos, _)| pos.clone())
            .collect()
    }

    /// Vessels not heard for longer than this are considered gone. AIS rules
    /// require the slowest transmitters (Class A anchored, Class B at or below
    /// 2 knots) to report at least every 3 minutes; 5 minutes leaves room for
    /// a missed transmission without holding on to departed vessels.
    pub const STALE_AFTER_SECS: i64 = 5 * 60;

    /// Drop vessels whose last report is older than `STALE_AFTER_SECS`, so
    /// endpoints and metrics do not keep reporting vessels that left range.
    pub fn prune_stale(&mut self, now: DateTime<Utc>) {
        let cutoff = now - chrono::Duration::seconds(Self::STALE_AFTER_SECS);
        self.vessels
            .retain(|_, (pos, _)| heard_at(pos).is_some_and(|t| t >= cutoff));
    }

    pub fn len(&self) -> usize {
        self.vessels.len()
    }

    pub fn is_empty(&self) -> bool {
        self.vessels.is_empty()
    }
}

/// When a report was heard, from the UTC timestamp the decoder stamps on it.
/// Unparseable timestamps count as never heard, so they are pruned as stale.
fn heard_at(pos: &PositionData) -> Option<DateTime<Utc>> {
    chrono::NaiveDateTime::parse_from_str(&pos.timestamp, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|naive| DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc))
}

/// Reported speed in knots, if the vessel actually reported one. AIS encodes
/// "not available" as 102.2 knots, which is not a real speed.
fn usable_speed(pos: &PositionData) -> Option<f32> {
    pos.speed_kn.filter(|&s| s < 102.0)
}

/// Coarse activity bucket used as the `status` label of the
/// `sdr_ais_tracked_vessels` metric. The strings match the `Debug` formatting
/// of `rs162`'s `NavigationStatus` variants that `PositionData::nav_status`
/// carries.
pub fn activity_bucket(pos: &PositionData) -> &'static str {
    match pos.nav_status.as_deref() {
        Some("Moored") | Some("AtAnchor") => "moored",
        Some("UnderWayUsingEngine")
        | Some("UnderWaySailing")
        | Some("PowerDrivenVesselTowingAstern")
        | Some("PowerDrivenVesselPushingAhead") => "moving",
        // Aground, fishing, restricted manoeuvrability, ... are neither.
        Some(_) => "other",
        // Class B position reports carry no navigation status, so fall back
        // to the reported speed.
        None => match usable_speed(pos) {
            Some(s) if s >= 0.5 => "moving",
            Some(_) => "moored",
            None => "other",
        },
    }
}

/// Upper bound on per-vessel speed series emitted in one scrape. Amsterdam
/// sees a few hundred live vessels; the cap keeps a pathological table
/// (thousands of stale or hostile MMSIs) from exploding scrape cardinality.
pub const METRICS_SPEED_SERIES_CAP: usize = 512;

/// Render the vessel table in Prometheus text exposition format, for the
/// cluster's VictoriaMetrics to scrape. Values are gauges computed from the
/// table at scrape time.
pub fn render_metrics(table: &VesselTable) -> String {
    let mut moored = 0;
    let mut moving = 0;
    let mut other = 0;
    for pos in table.iter() {
        match activity_bucket(pos) {
            "moored" => moored += 1,
            "moving" => moving += 1,
            _ => other += 1,
        }
    }

    let mut out = format!(
        "# HELP sdr_ais_tracked_vessels Vessels currently tracked, bucketed by coarse activity.\n\
         # TYPE sdr_ais_tracked_vessels gauge\n\
         sdr_ais_tracked_vessels{{status=\"moored\"}} {moored}\n\
         sdr_ais_tracked_vessels{{status=\"moving\"}} {moving}\n\
         sdr_ais_tracked_vessels{{status=\"other\"}} {other}\n\
         \n\
         # HELP sdr_ais_vessel_speed_knots Most recently reported speed per vessel; \
         only the {METRICS_SPEED_SERIES_CAP} most recently heard vessels are exported.\n\
         # TYPE sdr_ais_vessel_speed_knots gauge\n"
    );

    for pos in table.most_recent(METRICS_SPEED_SERIES_CAP) {
        if let Some(speed) = usable_speed(&pos) {
            let _ = writeln!(
                out,
                "sdr_ais_vessel_speed_knots{{mmsi=\"{}\"}} {speed}",
                pos.mmsi
            );
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(mmsi: u32, speed_kn: Option<f32>, nav_status: Option<&str>) -> PositionData {
        PositionData {
            timestamp: "2026-12-30 12:00:00".to_string(),
            channel: 'A',
            mmsi,
            lat: Some(52.4),
            lon: Some(4.8),
            speed_kn,
            course_deg: None,
            heading: None,
            nav_status: nav_status.map(str::to_string),
            ship_name: None,
            signal_level: 0.0,
        }
    }

    #[test]
    fn activity_bucket_uses_nav_status_then_speed() {
        assert_eq!(
            activity_bucket(&position(1, Some(0.0), Some("Moored"))),
            "moored"
        );
        assert_eq!(
            activity_bucket(&position(2, Some(0.0), Some("AtAnchor"))),
            "moored"
        );
        assert_eq!(
            activity_bucket(&position(3, Some(12.0), Some("UnderWayUsingEngine"))),
            "moving"
        );
        assert_eq!(
            activity_bucket(&position(4, None, Some("Aground"))),
            "other"
        );
        // Class B: no nav status, so classify by speed.
        assert_eq!(activity_bucket(&position(5, Some(0.0), None)), "moored");
        assert_eq!(activity_bucket(&position(6, Some(8.2), None)), "moving");
        // 102.2 knots is the AIS "not available" sentinel, not a moving vessel.
        assert_eq!(activity_bucket(&position(7, Some(102.2), None)), "other");
        assert_eq!(activity_bucket(&position(8, None, None)), "other");
    }

    #[test]
    fn render_metrics_counts_and_speeds() {
        let mut table = VesselTable::new();
        table.insert(position(1, Some(0.0), Some("Moored")));
        table.insert(position(2, Some(8.2), Some("UnderWayUsingEngine")));
        table.insert(position(3, None, Some("Aground")));

        let out = render_metrics(&table);
        assert!(out.contains("sdr_ais_tracked_vessels{status=\"moored\"} 1"));
        assert!(out.contains("sdr_ais_tracked_vessels{status=\"moving\"} 1"));
        assert!(out.contains("sdr_ais_tracked_vessels{status=\"other\"} 1"));
        assert!(out.contains("sdr_ais_vessel_speed_knots{mmsi=\"2\"} 8.2"));
        // Vessels without a usable speed get no speed series.
        assert!(!out.contains("mmsi=\"3\""));
    }

    #[test]
    fn prune_stale_drops_vessels_no_longer_heard() {
        let mut table = VesselTable::new();
        // Heard "now" (2026-12-30 12:00:00).
        table.insert(position(1, Some(0.0), Some("Moored")));
        // Heard 5m01s ago: stale.
        let mut old = position(2, Some(8.2), Some("UnderWayUsingEngine"));
        old.timestamp = "2026-12-30 11:54:59".to_string();
        table.insert(old);
        // Heard exactly 5m ago: still within the cutoff.
        let mut edge = position(3, Some(4.0), None);
        edge.timestamp = "2026-12-30 11:55:00".to_string();
        table.insert(edge);

        let now = heard_at(&position(0, None, None)).unwrap();
        table.prune_stale(now);

        let out = render_metrics(&table);
        assert!(out.contains("mmsi=\"1\""));
        assert!(!out.contains("mmsi=\"2\""));
        assert!(out.contains("mmsi=\"3\""));
        assert!(out.contains("sdr_ais_tracked_vessels{status=\"moored\"} 1"));
    }

    #[test]
    fn render_metrics_caps_speed_series_at_most_recent() {
        let mut table = VesselTable::new();
        for mmsi in 0..(METRICS_SPEED_SERIES_CAP as u32 + 10) {
            table.insert(position(mmsi, Some(1.0), None));
        }

        let out = render_metrics(&table);
        let speed_lines = out
            .lines()
            .filter(|l| l.starts_with("sdr_ais_vessel_speed_knots{"))
            .count();
        assert_eq!(speed_lines, METRICS_SPEED_SERIES_CAP);
        // The oldest vessels fall off the end; the most recent survive.
        assert!(!out.contains("mmsi=\"0\""));
        assert!(out.contains(&format!("mmsi=\"{}\"", METRICS_SPEED_SERIES_CAP as u32 + 9)));
        // The count gauge still covers the whole table.
        assert!(out.contains(&format!(
            "sdr_ais_tracked_vessels{{status=\"moving\"}} {}",
            METRICS_SPEED_SERIES_CAP + 10
        )));
    }
}
