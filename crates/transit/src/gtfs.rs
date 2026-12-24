//! A GTFS feed read from its zip into plain tables, one feed at a time.
//! `stop_times.txt` and `shapes.txt` are streamed from the zip, never held as
//! text; the rest is small. Common GTFS quirks are handled here or counted in
//! `warnings`.

use crate::intern::Interner;
use anyhow::{Context, Result, bail};
use chrono::{Datelike, NaiveDate};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read;
use std::path::Path;

pub struct Agency {
    pub id: String,
    pub name: String,
    pub tz: chrono_tz::Tz,
}

pub struct Stop {
    pub id: String,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    /// 0 a stop or platform, 1 a station, 2 an entrance, 3 a node, 4 a boarding area.
    pub location_type: u8,
    pub wheelchair: u8,
    pub parent: String,
    pub tz: Option<chrono_tz::Tz>,
}

pub struct Route {
    pub id: String,
    pub agency: u32,
    pub short: String,
    pub long: String,
    pub rtype: u16,
    pub color: String,
    pub text_color: String,
}

pub struct Trip {
    pub id: String,
    pub route: u32,
    pub service: u32,
    pub headsign: String,
    /// GTFS bikes_allowed: 0 unknown, 1 yes, 2 no.
    pub bikes: u8,
    pub wheelchair: u8,
    /// Interned block id; 0 for none.
    pub block: u32,
    /// Interned shape id; 0 for none.
    pub shape: u32,
}

/// One row of stop_times, before grouping by trip.
#[derive(Clone, Copy)]
pub struct StopTime {
    pub trip: u32,
    pub seq: u32,
    pub stop: u32,
    /// Seconds after noon minus 12 h of the service day; -1 when empty.
    pub arr: i32,
    pub dep: i32,
    /// Interned stop headsign; 0 is "".
    pub headsign: u32,
    pub pickup: u8,
    pub drop: u8,
}

/// A row of transfers.txt, by index into this feed's stops, trips and routes.
#[derive(Clone, Copy, Debug)]
pub struct Transfer {
    pub from_stop: Option<u32>,
    pub to_stop: Option<u32>,
    pub from_trip: Option<u32>,
    pub to_trip: Option<u32>,
    pub from_route: Option<u32>,
    pub to_route: Option<u32>,
    pub kind: u8,
    pub min: Option<u32>,
}

pub struct Frequency {
    pub trip: u32,
    pub start: i32,
    pub end: i32,
    pub headway: i32,
    pub exact: bool,
}

pub struct Feed {
    pub id: String,
    pub agencies: Vec<Agency>,
    pub stops: Vec<Stop>,
    pub stop_index: HashMap<String, u32>,
    pub routes: Vec<Route>,
    pub trips: Vec<Trip>,
    /// Service id -> the local dates it runs, within the window asked for.
    pub services: Vec<Vec<NaiveDate>>,
    /// Sorted by trip, then sequence.
    pub stop_times: Vec<StopTime>,
    pub headsigns: Vec<String>,
    pub blocks: Vec<String>,
    pub shape_ids: Vec<String>,
    pub transfers: Vec<Transfer>,
    pub frequencies: Vec<Frequency>,
    /// The feed's own last service date (before clipping), for "valid until".
    pub last_date: Option<NaiveDate>,
    pub first_date: Option<NaiveDate>,
    /// Counts of quirks met: name -> how many.
    pub warnings: std::collections::BTreeMap<String, usize>,
}

impl Feed {
    pub fn warn(&mut self, what: &str, n: usize) {
        if n > 0 {
            *self.warnings.entry(what.to_string()).or_default() += n;
        }
    }

    pub fn agency_of_route(&self, route: u32) -> &Agency {
        &self.agencies[self.routes[route as usize].agency as usize]
    }
}

/// Columns of a table by name: headers trimmed of spaces and a byte-order mark
/// (some feeds write `agency_id, agency_name, ...`).
struct Columns(HashMap<String, usize>);

impl Columns {
    fn of(headers: &csv::ByteRecord) -> Columns {
        Columns(
            headers
                .iter()
                .enumerate()
                .map(|(i, h)| (String::from_utf8_lossy(h).trim_start_matches('\u{feff}').trim().to_string(), i))
                .collect(),
        )
    }

    fn get(&self, name: &str) -> Option<usize> {
        self.0.get(name).copied()
    }
}

/// A field, trimmed (some feeds pad values after commas), decoded tolerantly:
/// non-UTF-8 bytes (such as Windows-1252) get replacement characters, not an error.
fn field(r: &csv::ByteRecord, c: Option<usize>) -> std::borrow::Cow<'_, str> {
    let bytes = c.and_then(|c| r.get(c)).unwrap_or(b"");
    match std::str::from_utf8(bytes) {
        Ok(s) => std::borrow::Cow::Borrowed(s.trim()),
        Err(_) => std::borrow::Cow::Owned(String::from_utf8_lossy(bytes).trim().to_string()),
    }
}

/// GTFS H:MM:SS, hours past 24 allowed; -1 when empty, unreadable, or overflowing `i32`.
pub fn seconds(t: &str) -> i32 {
    let mut it = t.trim().split(':');
    let (Some(h), Some(m), Some(s), None) = (it.next(), it.next(), it.next(), it.next()) else {
        return -1;
    };
    let (Ok(h), Ok(m), Ok(s)) = (h.trim().parse::<i32>(), m.parse::<i32>(), s.parse::<i32>()) else {
        return -1;
    };
    if h < 0 || !(0..60).contains(&m) || !(0..61).contains(&s) {
        return -1;
    }
    h.checked_mul(3600)
        .and_then(|x| x.checked_add(m * 60))
        .and_then(|x| x.checked_add(s))
        .unwrap_or(-1)
}

fn date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s.trim(), "%Y%m%d").ok()
}

fn reader<R: Read>(r: R) -> csv::Reader<R> {
    csv::ReaderBuilder::new().flexible(true).has_headers(true).from_reader(r)
}

/// Maximum uncompressed bytes allowed for a single streamed GTFS table (8 GiB).
/// National GTFS feeds routinely exceed 2 GiB in `stop_times.txt` (e.g. ~2.8–3.8 GiB)
/// and are streamed row-by-row rather than buffered in memory.
pub const MAX_ZIP_ENTRY_BYTES: u64 = 8 * 1024 * 1024 * 1024;
/// Maximum cumulative uncompressed bytes allowed across all tables read from one archive (16 GiB).
pub const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Maximum uncompressed bytes allowed when reading a whole text entry into memory (16 MiB).
pub const MAX_TEXT_ENTRY_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum byte length allowed for a single CSV record (header or row) in a GTFS table (1 MiB).
pub const MAX_CSV_RECORD_BYTES: u64 = 1024 * 1024;
/// Maximum CSV rows allowed in a single GTFS table.
pub const MAX_TABLE_ROWS: usize = 200_000_000;
/// Maximum `frequencies.txt` `end_time` in seconds after service-day origin (48 h).
pub const MAX_FREQ_END_SECS: i32 = 48 * 3600;
/// Maximum frequency-expanded departures allowed for one trip in a feed.
pub const MAX_FREQ_DEPARTURES_PER_TRIP: usize = 4096;
/// Maximum frequency-expanded departures allowed across a whole feed.
pub const MAX_FREQ_DEPARTURES_PER_FEED: usize = 2_000_000;

/// Streaming reader wrapper that refuses to read past per-entry and cumulative archive caps.
struct BoundedReader<'a, R> {
    inner: R,
    name: String,
    limit: u64,
    read: u64,
    archive_remaining: Option<&'a mut u64>,
}

impl<R: Read> Read for BoundedReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read = self.read.saturating_add(n as u64);
        if self.read > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{}: uncompressed size exceeds {} byte limit", self.name, self.limit),
            ));
        }
        if let Some(rem) = self.archive_remaining.as_deref_mut() {
            if (n as u64) > *rem {
                *rem = 0;
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{}: cumulative archive uncompressed size exceeds limit", self.name),
                ));
            }
            *rem -= n as u64;
        }
        Ok(n)
    }
}

fn safe_entry_name(name: &str) -> Result<()> {
    if name.is_empty() || name.contains('\\') {
        bail!("invalid GTFS entry name: {name:?}");
    }
    let mut any = false;
    for comp in Path::new(name).components() {
        match comp {
            std::path::Component::Normal(_) => any = true,
            _ => bail!("invalid GTFS entry path: {name:?}"),
        }
    }
    if !any {
        bail!("invalid GTFS entry name: {name:?}");
    }
    Ok(())
}

enum ArchiveKind {
    Zip(zip::ZipArchive<std::fs::File>),
    Dir(std::path::PathBuf),
}

/// A feed: its zip, or a directory of its text files (the test fixtures).
pub struct Archive {
    kind: ArchiveKind,
    remaining_bytes: u64,
}

impl Archive {
    pub fn open(path: &Path) -> Result<Archive> {
        Self::open_with_limit(path, MAX_ARCHIVE_UNCOMPRESSED_BYTES)
    }

    pub(crate) fn open_with_limit(path: &Path, total_limit: u64) -> Result<Archive> {
        if path.is_dir() {
            return Ok(Archive {
                kind: ArchiveKind::Dir(path.to_path_buf()),
                remaining_bytes: total_limit,
            });
        }
        let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        Ok(Archive {
            kind: ArchiveKind::Zip(zip::ZipArchive::new(file).with_context(|| format!("{} isn't a zip", path.display()))?),
            remaining_bytes: total_limit,
        })
    }

    /// A file of the feed, streamed with an explicit uncompressed byte cap; None if it hasn't one.
    pub fn file_bounded(&mut self, name: &str, max_bytes: u64) -> Result<Option<Box<dyn Read + '_>>> {
        safe_entry_name(name)?;
        match &mut self.kind {
            ArchiveKind::Zip(z) => Self::zip_entry(z, name, max_bytes, &mut self.remaining_bytes),
            ArchiveKind::Dir(d) => Self::dir_entry(d, name, max_bytes, &mut self.remaining_bytes),
        }
    }

    fn zip_entry<'a>(
        z: &'a mut zip::ZipArchive<std::fs::File>,
        name: &str,
        max_bytes: u64,
        remaining_bytes: &'a mut u64,
    ) -> Result<Option<Box<dyn Read + 'a>>> {
        match z.by_name(name) {
            Ok(e) => {
                if e.enclosed_name().is_none() || !e.is_file() || e.unix_mode().is_some_and(|m| (m & 0o170000) == 0o120000) {
                    bail!("{name}: unsafe or non-regular zip entry");
                }
                if e.size() > max_bytes {
                    bail!("{name}: declared uncompressed size {} exceeds {} byte limit", e.size(), max_bytes);
                }
                if e.size() > *remaining_bytes {
                    bail!(
                        "{name}: declared uncompressed size {} exceeds remaining archive limit {}",
                        e.size(),
                        *remaining_bytes
                    );
                }
                Ok(Some(Box::new(BoundedReader {
                    inner: e,
                    name: name.to_string(),
                    limit: max_bytes,
                    read: 0,
                    archive_remaining: Some(remaining_bytes),
                })))
            }
            Err(zip::result::ZipError::FileNotFound) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn dir_entry<'a>(d: &Path, name: &str, max_bytes: u64, remaining_bytes: &'a mut u64) -> Result<Option<Box<dyn Read + 'a>>> {
        let mut cur = d.to_path_buf();
        let mut meta = None;
        for comp in Path::new(name).components() {
            cur.push(comp);
            match std::fs::symlink_metadata(&cur) {
                Ok(m) => {
                    if m.file_type().is_symlink() {
                        bail!("{name}: symlinks are not allowed in GTFS directories");
                    }
                    meta = Some(m);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e.into()),
            }
        }
        let meta = meta.context("empty GTFS entry name")?;
        if !meta.is_file() {
            bail!("{name}: GTFS entry is not a regular file");
        }
        let canon_dir = d.canonicalize().with_context(|| format!("canonicalizing {}", d.display()))?;
        let canon_file = cur.canonicalize().with_context(|| format!("canonicalizing {}", cur.display()))?;
        if !canon_file.starts_with(&canon_dir) {
            bail!("{name}: path escapes GTFS directory");
        }
        if meta.len() > max_bytes {
            bail!("{name}: file size {} exceeds {} byte limit", meta.len(), max_bytes);
        }
        if meta.len() > *remaining_bytes {
            bail!("{name}: file size {} exceeds remaining archive limit {}", meta.len(), *remaining_bytes);
        }
        let f = std::fs::File::open(&cur)?;
        Ok(Some(Box::new(BoundedReader {
            inner: std::io::BufReader::new(f),
            name: name.to_string(),
            limit: max_bytes,
            read: 0,
            archive_remaining: Some(remaining_bytes),
        })))
    }

    /// A file of the feed, streamed; None if it hasn't one.
    #[cfg(test)]
    fn file(&mut self, name: &str) -> Result<Option<Box<dyn Read + '_>>> {
        self.file_bounded(name, MAX_ZIP_ENTRY_BYTES)
    }
}

/// Conservative per-table uncompressed byte cap: reserves the full 8 GiB
/// streaming budget for `stop_times.txt` and `shapes.txt`, while tightening
/// small metadata/index tables.
fn table_byte_limit(name: &str) -> u64 {
    match name {
        "stop_times.txt" | "shapes.txt" => MAX_ZIP_ENTRY_BYTES,
        "agency.txt" | "feed_info.txt" => MAX_TEXT_ENTRY_BYTES,
        "trips.txt" | "stops.txt" | "calendar_dates.txt" | "transfers.txt" | "frequencies.txt" => 512 * 1024 * 1024,
        _ => 256 * 1024 * 1024,
    }
}

/// Reader wrapper enforcing a per-CSV-record byte limit before `csv::ByteRecord`
/// can allocate unbounded memory on newline-free or unclosed-quote single records.
struct RecordBoundedReader<R> {
    inner: R,
    name: String,
    read: u64,
    record_start: std::rc::Rc<std::cell::Cell<u64>>,
    max_record_bytes: u64,
}

impl<R: Read> Read for RecordBoundedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.read = self.read.saturating_add(n as u64);
        // Allow up to 64 KiB for `csv::Reader`'s internal read-ahead buffer.
        const CSV_BUF_SLACK: u64 = 64 * 1024;
        if self.read.saturating_sub(self.record_start.get()) > self.max_record_bytes.saturating_add(CSV_BUF_SLACK) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{}: CSV record exceeds {} byte limit", self.name, self.max_record_bytes),
            ));
        }
        Ok(n)
    }
}

/// Reads every row of a table with `each`, if the feed has it and it isn't excluded.
fn table(z: &mut Archive, name: &str, exclude: &HashSet<String>, mut each: impl FnMut(&Columns, &csv::ByteRecord) -> Result<()>) -> Result<bool> {
    if exclude.contains(name) {
        return Ok(false);
    }
    let Some(entry) = z.file_bounded(name, table_byte_limit(name))? else {
        return Ok(false);
    };
    let record_start = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let bounded = RecordBoundedReader {
        inner: entry,
        name: name.to_string(),
        read: 0,
        record_start: std::rc::Rc::clone(&record_start),
        max_record_bytes: MAX_CSV_RECORD_BYTES,
    };
    let mut rows = reader(bounded);
    let cols = Columns::of(rows.byte_headers().with_context(|| format!("reading {name} header"))?);
    record_start.set(rows.position().byte());
    let mut r = csv::ByteRecord::new();
    let mut count = 0usize;
    while rows.read_byte_record(&mut r).with_context(|| format!("reading {name}"))? {
        record_start.set(rows.position().byte());
        count += 1;
        if count > MAX_TABLE_ROWS {
            bail!("{name}: row count exceeds {MAX_TABLE_ROWS} limit");
        }
        each(&cols, &r)?;
    }
    Ok(true)
}

/// What to read: the dates wanted (service dates outside are dropped), and
/// the files the ledger leaves out.
pub struct Options {
    pub first: NaiveDate,
    pub last: NaiveDate,
    pub exclude: HashSet<String>,
}

/// Whether `(lat, lon)` is finite and within WGS84 degree bounds.
pub(crate) fn valid_wgs84(lat: f64, lon: f64) -> bool {
    lat.is_finite() && lon.is_finite() && (-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon)
}

#[derive(Default)]
struct Services {
    index: HashMap<String, u32>,
    dates: Vec<BTreeSet<NaiveDate>>,
    first_date: Option<NaiveDate>,
    last_date: Option<NaiveDate>,
}

impl Services {
    fn id(&mut self, sid: &str) -> u32 {
        *self.index.entry(sid.to_string()).or_insert_with(|| {
            self.dates.push(Default::default());
            self.dates.len() as u32 - 1
        })
    }

    fn note(&mut self, d: NaiveDate) {
        self.first_date = Some(self.first_date.map_or(d, |f| f.min(d)));
        self.last_date = Some(self.last_date.map_or(d, |l| l.max(d)));
    }
}

fn load_agencies(z: &mut Archive, id: &str, ex: &HashSet<String>) -> Result<(Vec<Agency>, HashMap<String, u32>)> {
    let mut agency_index: HashMap<String, u32> = HashMap::new();
    let mut agencies = Vec::new();
    table(z, "agency.txt", ex, |c, r| {
        let tz = field(r, c.get("agency_timezone"));
        let tz: chrono_tz::Tz = tz.parse().map_err(|_| anyhow::anyhow!("{id}: agency time zone {tz:?} isn't known"))?;
        let aid = field(r, c.get("agency_id")).to_string();
        agency_index.insert(aid.clone(), agencies.len() as u32);
        agencies.push(Agency {
            id: aid,
            name: field(r, c.get("agency_name")).to_string(),
            tz,
        });
        Ok(())
    })?;
    if agencies.is_empty() {
        bail!("{id}: no agency.txt");
    }
    Ok((agencies, agency_index))
}

fn load_stops(z: &mut Archive, feed: &mut Feed, ex: &HashSet<String>) -> Result<()> {
    let mut stops = Vec::new();
    let mut stop_index = HashMap::new();
    let mut zero = 0;
    table(z, "stops.txt", ex, |c, r| {
        let sid = field(r, c.get("stop_id")).to_string();
        let raw_lat: f64 = field(r, c.get("stop_lat")).parse().unwrap_or(0.0);
        let raw_lon: f64 = field(r, c.get("stop_lon")).parse().unwrap_or(0.0);
        let (lat, lon) = if valid_wgs84(raw_lat, raw_lon) { (raw_lat, raw_lon) } else { (0.0, 0.0) };
        if lat.abs() < 1e-6 && lon.abs() < 1e-6 {
            zero += 1;
        }
        stop_index.insert(sid.clone(), stops.len() as u32);
        stops.push(Stop {
            id: sid,
            name: field(r, c.get("stop_name")).to_string(),
            lat,
            lon,
            location_type: field(r, c.get("location_type")).parse().unwrap_or(0),
            parent: field(r, c.get("parent_station")).to_string(),
            tz: field(r, c.get("stop_timezone")).parse().ok(),
            wheelchair: field(r, c.get("wheelchair_boarding")).parse::<u8>().unwrap_or(0).min(2),
        });
        Ok(())
    })?;
    feed.stops = stops;
    feed.stop_index = stop_index;
    feed.warn("stops at 0,0 (not boardable)", zero);
    Ok(())
}

fn load_routes(z: &mut Archive, feed: &mut Feed, agency_index: &HashMap<String, u32>, ex: &HashSet<String>) -> Result<HashMap<String, u32>> {
    let mut route_index = HashMap::new();
    let mut routes = Vec::new();
    let single_agency = feed.agencies.len() == 1;
    let mut unknown_agency = 0;
    table(z, "routes.txt", ex, |c, r| {
        let aid = field(r, c.get("agency_id"));
        let agency = match agency_index.get(aid.as_ref()) {
            Some(&a) => a,
            None if single_agency || aid.is_empty() => 0,
            None => {
                unknown_agency += 1;
                0
            }
        };
        let rid = field(r, c.get("route_id")).to_string();
        route_index.insert(rid.clone(), routes.len() as u32);
        routes.push(Route {
            id: rid,
            agency,
            short: field(r, c.get("route_short_name")).to_string(),
            long: field(r, c.get("route_long_name")).to_string(),
            rtype: field(r, c.get("route_type")).parse().unwrap_or(3),
            color: field(r, c.get("route_color")).to_string(),
            text_color: field(r, c.get("route_text_color")).to_string(),
        });
        Ok(())
    })?;
    feed.routes = routes;
    feed.warn("routes naming an unknown agency", unknown_agency);
    Ok(route_index)
}

fn load_services(z: &mut Archive, feed: &mut Feed, opts: &Options) -> Result<Services> {
    // Services: calendar, then calendar_dates' additions and removals, kept
    // within the window (a day either side, for the change to UTC).
    let lo = opts.first.pred_opt().unwrap_or(opts.first);
    let hi = opts.last.succ_opt().unwrap_or(opts.last);
    let mut services = Services::default();
    table(z, "calendar.txt", &opts.exclude, |c, r| {
        let s = services.id(&field(r, c.get("service_id"))) as usize;
        let (Some(start), Some(end)) = (date(&field(r, c.get("start_date"))), date(&field(r, c.get("end_date")))) else {
            return Ok(());
        };
        let days = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"].map(|d| field(r, c.get(d)) == "1");
        if days.iter().any(|&d| d) {
            services.note(start);
            services.note(end);
        }
        let mut d = start.max(lo);
        let until = end.min(hi);
        while d <= until {
            if days[d.weekday().num_days_from_monday() as usize] {
                services.dates[s].insert(d);
            }
            let Some(next) = d.succ_opt() else { break };
            d = next;
        }
        Ok(())
    })?;
    table(z, "calendar_dates.txt", &opts.exclude, |c, r| {
        let s = services.id(&field(r, c.get("service_id"))) as usize;
        let Some(d) = date(&field(r, c.get("date"))) else { return Ok(()) };
        match field(r, c.get("exception_type")).as_ref() {
            "1" => {
                services.note(d);
                if (lo..=hi).contains(&d) {
                    services.dates[s].insert(d);
                }
            }
            "2" => {
                services.dates[s].remove(&d);
            }
            _ => {}
        }
        Ok(())
    })?;
    feed.first_date = services.first_date;
    feed.last_date = services.last_date;
    Ok(services)
}

fn load_trips(
    z: &mut Archive,
    feed: &mut Feed,
    route_index: &HashMap<String, u32>,
    services: &mut Services,
    ex: &HashSet<String>,
) -> Result<HashMap<String, u32>> {
    let mut trip_index = HashMap::new();
    let mut trips = Vec::new();
    let mut blocks = Interner::new();
    let mut shapes = Interner::new();
    let mut no_route = 0;
    table(z, "trips.txt", ex, |c, r| {
        let Some(&route) = route_index.get(field(r, c.get("route_id")).as_ref()) else {
            no_route += 1;
            return Ok(());
        };
        let tid = field(r, c.get("trip_id")).to_string();
        trip_index.insert(tid.clone(), trips.len() as u32);
        trips.push(Trip {
            id: tid,
            route,
            service: services.id(&field(r, c.get("service_id"))),
            headsign: field(r, c.get("trip_headsign")).to_string(),
            bikes: field(r, c.get("bikes_allowed")).parse().unwrap_or(0),
            wheelchair: field(r, c.get("wheelchair_accessible")).parse().unwrap_or(0),
            block: blocks.get(&field(r, c.get("block_id"))),
            shape: shapes.get(&field(r, c.get("shape_id"))),
        });
        Ok(())
    })?;
    feed.trips = trips;
    feed.blocks = blocks.into_strings();
    feed.shape_ids = shapes.into_strings();
    feed.warn("trips naming an unknown route", no_route);
    Ok(trip_index)
}

fn load_stop_times(z: &mut Archive, id: &str, feed: &mut Feed, trip_index: &HashMap<String, u32>, ex: &HashSet<String>) -> Result<()> {
    let mut headsigns = Interner::new();
    let mut rows = Vec::new();
    let mut unknown = 0;
    let has_times = table(z, "stop_times.txt", ex, |c, r| {
        let (Some(&trip), Some(&stop)) = (
            trip_index.get(field(r, c.get("trip_id")).as_ref()),
            feed.stop_index.get(field(r, c.get("stop_id")).as_ref()),
        ) else {
            unknown += 1;
            return Ok(());
        };
        rows.push(StopTime {
            trip,
            seq: field(r, c.get("stop_sequence")).parse().unwrap_or(0),
            stop,
            arr: seconds(&field(r, c.get("arrival_time"))),
            dep: seconds(&field(r, c.get("departure_time"))),
            headsign: headsigns.get(&field(r, c.get("stop_headsign"))),
            pickup: field(r, c.get("pickup_type")).parse().unwrap_or(0),
            drop: field(r, c.get("drop_off_type")).parse().unwrap_or(0),
        });
        Ok(())
    })?;
    if !has_times {
        bail!("{id}: no stop_times.txt");
    }
    feed.warn("stop times naming an unknown trip or stop", unknown);
    rows.sort_unstable_by_key(|r| (r.trip, r.seq));
    let dupes = rows.windows(2).filter(|w| w[0].trip == w[1].trip && w[0].seq == w[1].seq).count();
    feed.warn("duplicate stop sequence numbers", dupes);
    feed.stop_times = rows;
    feed.headsigns = headsigns.into_strings();
    Ok(())
}

fn load_transfers(z: &mut Archive, feed: &mut Feed, trip_index: &HashMap<String, u32>, route_index: &HashMap<String, u32>, ex: &HashSet<String>) -> Result<()> {
    let mut transfers = Vec::new();
    table(z, "transfers.txt", ex, |c, r| {
        let opt = |col: &str, index: &HashMap<String, u32>| -> Option<u32> {
            let v = field(r, c.get(col));
            if v.is_empty() { None } else { index.get(v.as_ref()).copied() }
        };
        transfers.push(Transfer {
            from_stop: opt("from_stop_id", &feed.stop_index),
            to_stop: opt("to_stop_id", &feed.stop_index),
            from_trip: opt("from_trip_id", trip_index),
            to_trip: opt("to_trip_id", trip_index),
            from_route: opt("from_route_id", route_index),
            to_route: opt("to_route_id", route_index),
            kind: field(r, c.get("transfer_type")).parse().unwrap_or(0),
            min: field(r, c.get("min_transfer_time")).parse().ok(),
        });
        Ok(())
    })?;
    feed.transfers = transfers;
    Ok(())
}

fn load_frequencies(z: &mut Archive, id: &str, feed: &mut Feed, trip_index: &HashMap<String, u32>, ex: &HashSet<String>) -> Result<()> {
    let mut frequencies = Vec::new();
    let mut freq_per_trip: HashMap<u32, usize> = HashMap::new();
    let mut freq_total: usize = 0;
    table(z, "frequencies.txt", ex, |c, r| {
        if let Some(&trip) = trip_index.get(field(r, c.get("trip_id")).as_ref()) {
            let (start, end) = (seconds(&field(r, c.get("start_time"))), seconds(&field(r, c.get("end_time"))));
            let headway: i32 = field(r, c.get("headway_secs")).parse().unwrap_or(0);
            if start >= 0 && end > start {
                if headway < 1 {
                    bail!("{id}: frequencies.txt headway_secs {headway} must be >= 1");
                }
                if end > MAX_FREQ_END_SECS {
                    bail!("{id}: frequencies.txt end_time {end}s exceeds {MAX_FREQ_END_SECS}s limit");
                }
                let count = ((i64::from(end) - i64::from(start) - 1) / i64::from(headway) + 1) as usize;
                let trip_count = freq_per_trip.entry(trip).or_default();
                *trip_count = trip_count.saturating_add(count);
                if *trip_count > MAX_FREQ_DEPARTURES_PER_TRIP {
                    bail!("{id}: trip frequency expansion ({trip_count}) exceeds {MAX_FREQ_DEPARTURES_PER_TRIP} limit");
                }
                freq_total = freq_total.saturating_add(count);
                if freq_total > MAX_FREQ_DEPARTURES_PER_FEED {
                    bail!("{id}: total frequency expansion ({freq_total}) exceeds {MAX_FREQ_DEPARTURES_PER_FEED} limit");
                }
                frequencies.push(Frequency {
                    trip,
                    start,
                    end,
                    headway,
                    exact: field(r, c.get("exact_times")) == "1",
                });
            }
        }
        Ok(())
    })?;
    feed.frequencies = frequencies;
    Ok(())
}

pub fn load(path: &Path, id: &str, opts: &Options) -> Result<Feed> {
    let mut z = Archive::open(path)?;
    let ex = &opts.exclude;
    let mut feed = Feed {
        id: id.to_string(),
        agencies: Vec::new(),
        stops: Vec::new(),
        stop_index: HashMap::new(),
        routes: Vec::new(),
        trips: Vec::new(),
        services: Vec::new(),
        stop_times: Vec::new(),
        headsigns: Vec::new(),
        blocks: Vec::new(),
        shape_ids: Vec::new(),
        transfers: Vec::new(),
        frequencies: Vec::new(),
        last_date: None,
        first_date: None,
        warnings: Default::default(),
    };
    let (agencies, agency_index) = load_agencies(&mut z, id, ex)?;
    feed.agencies = agencies;
    load_stops(&mut z, &mut feed, ex)?;
    let route_index = load_routes(&mut z, &mut feed, &agency_index, ex)?;
    let mut services = load_services(&mut z, &mut feed, opts)?;
    let trip_index = load_trips(&mut z, &mut feed, &route_index, &mut services, ex)?;
    feed.services = services.dates.into_iter().map(|s| s.into_iter().collect()).collect();
    load_stop_times(&mut z, id, &mut feed, &trip_index, ex)?;
    load_transfers(&mut z, &mut feed, &trip_index, &route_index, ex)?;
    load_frequencies(&mut z, id, &mut feed, &trip_index, ex)?;
    Ok(feed)
}

/// The points of the shapes asked for, in order: shape id -> [lon, lat] each.
/// Streamed from shapes.txt, keeping only those wanted.
pub fn shapes(path: &Path, wanted: &HashSet<&str>, exclude: &HashSet<String>) -> Result<HashMap<String, Vec<[f64; 2]>>> {
    let mut z = Archive::open(path)?;
    let mut rows: HashMap<String, Vec<(u32, [f64; 2])>> = HashMap::new();
    table(&mut z, "shapes.txt", exclude, |c, r| {
        let sid = field(r, c.get("shape_id"));
        if !wanted.contains(sid.as_ref()) {
            return Ok(());
        }
        let seq: u32 = field(r, c.get("shape_pt_sequence")).parse().unwrap_or(0);
        let Ok(lat) = field(r, c.get("shape_pt_lat")).parse::<f64>() else {
            return Ok(());
        };
        let Ok(lon) = field(r, c.get("shape_pt_lon")).parse::<f64>() else {
            return Ok(());
        };
        if !valid_wgs84(lat, lon) {
            return Ok(());
        }
        match rows.get_mut(sid.as_ref()) {
            Some(v) => v.push((seq, [lon, lat])),
            None => {
                rows.insert(sid.to_string(), vec![(seq, [lon, lat])]);
            }
        }
        Ok(())
    })?;
    Ok(rows
        .into_iter()
        .map(|(k, mut v)| {
            v.sort_by_key(|p| p.0);
            (k, v.into_iter().map(|p| p.1).collect())
        })
        .collect())
}

/// A text file from the zip, decoded tolerantly (licence files).
pub fn text(path: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let mut z = Archive::open(path)?;
    let Some(mut entry) = z.file_bounded(name, MAX_TEXT_ENTRY_BYTES)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    entry.read_to_end(&mut out)?;
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn seconds_parses_gtfs_times_and_rejects_overflows() {
        assert_eq!(seconds("00:00:00"), 0);
        assert_eq!(seconds("25:10:30"), 25 * 3600 + 630);
        assert_eq!(seconds("596523:14:07"), i32::MAX);
        // Would overflow i32 in h * 3600 + m * 60 + s.
        assert_eq!(seconds("596523:14:08"), -1);
        assert_eq!(seconds("596524:00:00"), -1);
        assert_eq!(seconds("999999999:00:00"), -1);
        assert_eq!(seconds("-1:00:00"), -1);
        assert_eq!(seconds("12:60:00"), -1);
        assert_eq!(seconds("12:00:00:00"), -1);
        assert_eq!(seconds(""), -1);
    }

    #[test]
    fn calendar_at_naive_date_max_does_not_panic() {
        let dir = std::env::temp_dir().join(format!("gtfs-max-date-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("agency.txt"),
            "agency_id,agency_name,agency_url,agency_timezone\nA,Test,https://example.org,UTC\n",
        )
        .unwrap();
        std::fs::write(dir.join("stops.txt"), "stop_id,stop_name,stop_lat,stop_lon\nS1,One,1.0,1.0\nS2,Two,1.01,1.0\n").unwrap();
        std::fs::write(dir.join("routes.txt"), "route_id,agency_id,route_short_name,route_type\nR1,A,1,3\n").unwrap();
        std::fs::write(dir.join("trips.txt"), "route_id,service_id,trip_id\nR1,SVC,T1\n").unwrap();
        std::fs::write(
            dir.join("stop_times.txt"),
            "trip_id,arrival_time,departure_time,stop_id,stop_sequence\nT1,08:00:00,08:00:00,S1,1\nT1,08:10:00,08:10:00,S2,2\n",
        )
        .unwrap();
        // Use the largest 4-digit year parseable by %Y%m%d and NaiveDate::MAX as window bound.
        std::fs::write(
            dir.join("calendar.txt"),
            "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nSVC,1,1,1,1,1,1,1,99991230,99991231\n",
        )
        .unwrap();
        let max_4digit = NaiveDate::from_ymd_opt(9999, 12, 31).unwrap();
        let opts = Options {
            first: max_4digit.pred_opt().unwrap(),
            last: NaiveDate::MAX,
            exclude: HashSet::new(),
        };
        let feed = load(&dir, "maxdate", &opts).unwrap();
        assert_eq!(feed.services[0].last().copied(), Some(max_4digit));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn zip_entry_size_cap_rejects_oversized_entries() {
        let path = std::env::temp_dir().join(format!("gtfs-zip-bomb-{}.zip", std::process::id()));
        {
            let file = std::fs::File::create(&path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            // 17 MiB of zeros compresses to ~17 KiB on disk but exceeds MAX_TEXT_ENTRY_BYTES.
            zw.start_file("license.txt", opts).unwrap();
            let chunk = vec![b'0'; 64 * 1024];
            for _ in 0..(17 * 1024 / 64) {
                zw.write_all(&chunk).unwrap();
            }
            zw.start_file("small.txt", opts).unwrap();
            zw.write_all(&[b'x'; 2048]).unwrap();
            zw.finish().unwrap();
        }
        // `text()` rejects the 17 MiB entry before allocating it.
        assert!(text(&path, "license.txt").is_err());
        // `file_bounded` enforces custom caps both via header size and streaming count.
        let mut archive = Archive::open(&path).unwrap();
        assert!(archive.file_bounded("small.txt", 1024).is_err());
        let mut ok = archive.file_bounded("small.txt", 4096).unwrap().unwrap();
        let mut buf = Vec::new();
        ok.read_to_end(&mut buf).unwrap();
        assert_eq!(buf.len(), 2048);

        // Verify BoundedReader itself stops streaming even when the underlying stream has no header check.
        let mut bounded = BoundedReader {
            inner: std::io::repeat(b'a'),
            name: "bomb.txt".to_string(),
            limit: 1024,
            read: 0,
            archive_remaining: None,
        };
        let mut out = Vec::new();
        let err = bounded.read_to_end(&mut out).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(out.len() <= 8192);

        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn archive_cumulative_limit_and_dir_bounds_and_symlinks_reject() {
        let dir = std::env::temp_dir().join(format!("gtfs-dir-sec-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Directory traversal and symlink escapes are refused.
        let outside = std::env::temp_dir().join(format!("gtfs-outside-{}.txt", std::process::id()));
        std::fs::write(&outside, b"secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, dir.join("agency.txt")).unwrap();
        let mut archive = Archive::open(&dir).unwrap();
        assert!(archive.file("../etc/passwd").is_err());
        #[cfg(unix)]
        assert!(archive.file("agency.txt").is_err(), "symlink must be refused");
        let _ = std::fs::remove_file(&outside);
        #[cfg(unix)]
        let _ = std::fs::remove_file(dir.join("agency.txt"));

        // 2. BoundedReader caps Archive::Dir entries and cumulative reads.
        std::fs::write(dir.join("a.txt"), vec![b'a'; 600]).unwrap();
        std::fs::write(dir.join("b.txt"), vec![b'b'; 600]).unwrap();
        let mut dir_arch = Archive::open_with_limit(&dir, 1000).unwrap();
        assert!(dir_arch.file_bounded("a.txt", 500).is_err());
        let mut buf = Vec::new();
        dir_arch.file_bounded("a.txt", 1000).unwrap().unwrap().read_to_end(&mut buf).unwrap();
        assert_eq!(buf.len(), 600);
        // Cumulative limit (1000) prevents reading another 600-byte file.
        assert!(dir_arch.file_bounded("b.txt", 1000).is_err());

        // 3. Zip cumulative limit stacks across entries.
        let zip_path = dir.join("multi.zip");
        {
            let file = std::fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
            zw.start_file("a.txt", opts).unwrap();
            zw.write_all(&vec![b'a'; 600]).unwrap();
            zw.start_file("b.txt", opts).unwrap();
            zw.write_all(&vec![b'b'; 600]).unwrap();
            zw.finish().unwrap();
        }
        let mut zip_arch = Archive::open_with_limit(&zip_path, 1000).unwrap();
        buf.clear();
        zip_arch.file_bounded("a.txt", 1000).unwrap().unwrap().read_to_end(&mut buf).unwrap();
        assert!(zip_arch.file_bounded("b.txt", 1000).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn frequencies_reject_unbounded_end_zero_headway_and_excessive_expansions() {
        let dir = std::env::temp_dir().join(format!("gtfs-freq-bounds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("agency.txt"),
            "agency_id,agency_name,agency_url,agency_timezone\nA,Test,https://example.org,UTC\n",
        )
        .unwrap();
        std::fs::write(dir.join("stops.txt"), "stop_id,stop_name,stop_lat,stop_lon\nS1,One,1.0,1.0\nS2,Two,1.01,1.0\n").unwrap();
        std::fs::write(dir.join("routes.txt"), "route_id,agency_id,route_short_name,route_type\nR1,A,1,3\n").unwrap();
        std::fs::write(dir.join("trips.txt"), "route_id,service_id,trip_id\nR1,SVC,T1\n").unwrap();
        std::fs::write(
            dir.join("stop_times.txt"),
            "trip_id,arrival_time,departure_time,stop_id,stop_sequence\nT1,08:00:00,08:00:00,S1,1\nT1,08:10:00,08:10:00,S2,2\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("calendar.txt"),
            "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nSVC,1,1,1,1,1,1,1,20261101,20261110\n",
        )
        .unwrap();
        let opts = Options {
            first: NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
            last: NaiveDate::from_ymd_opt(2026, 11, 10).unwrap(),
            exclude: HashSet::new(),
        };

        // 1. end_time > 48:00:00
        std::fs::write(
            dir.join("frequencies.txt"),
            "trip_id,start_time,end_time,headway_secs\nT1,06:00:00,49:00:00,1800\n",
        )
        .unwrap();
        assert!(load(&dir, "freq", &opts).is_err());

        // 2. headway_secs = 0
        std::fs::write(
            dir.join("frequencies.txt"),
            "trip_id,start_time,end_time,headway_secs\nT1,06:00:00,07:00:00,0\n",
        )
        .unwrap();
        assert!(load(&dir, "freq", &opts).is_err());

        // 3. Per-trip expansion > MAX_FREQ_DEPARTURES_PER_TRIP (00:00..02:00 at 1s = 7200 > 4096)
        std::fs::write(
            dir.join("frequencies.txt"),
            "trip_id,start_time,end_time,headway_secs\nT1,00:00:00,02:00:00,1\n",
        )
        .unwrap();
        assert!(load(&dir, "freq", &opts).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_finite_and_out_of_range_stop_and_shape_coords_are_rejected() {
        let dir = std::env::temp_dir().join(format!("gtfs-bad-coords-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("agency.txt"),
            "agency_id,agency_name,agency_url,agency_timezone\nA,Test,https://example.org,UTC\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("stops.txt"),
            concat!(
                "stop_id,stop_name,stop_lat,stop_lon\n",
                "GOOD1,Good One,45.5,-122.6\n",
                "GOOD2,Good Edge,-90.0,180.0\n",
                "BAD_NAN,Nan,NaN,-122.6\n",
                "BAD_INF,Inf,inf,-122.6\n",
                "BAD_NEGINF,NegInf,45.5,-inf\n",
                "BAD_RANGE_LAT,HighLat,999.0,-122.6\n",
                "BAD_RANGE_LON,HighLon,45.5,999.0\n",
                "BAD_LOW_LAT,LowLat,-90.1,0.0\n",
                "BAD_LOW_LON,LowLon,0.0,-180.1\n",
            ),
        )
        .unwrap();
        std::fs::write(dir.join("routes.txt"), "route_id,agency_id,route_short_name,route_type\nR1,A,1,3\n").unwrap();
        std::fs::write(dir.join("trips.txt"), "route_id,service_id,trip_id,shape_id\nR1,SVC,T1,SHP1\n").unwrap();
        std::fs::write(
            dir.join("stop_times.txt"),
            "trip_id,arrival_time,departure_time,stop_id,stop_sequence\nT1,08:00:00,08:00:00,GOOD1,1\nT1,08:10:00,08:10:00,GOOD2,2\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("calendar.txt"),
            "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nSVC,1,1,1,1,1,1,1,20261101,20261110\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("shapes.txt"),
            concat!(
                "shape_id,shape_pt_lat,shape_pt_lon,shape_pt_sequence\n",
                "SHP1,45.5,-122.6,1\n",
                "SHP1,NaN,-122.6,2\n",
                "SHP1,inf,-122.6,3\n",
                "SHP1,45.5,-inf,4\n",
                "SHP1,999.0,-122.6,5\n",
                "SHP1,45.5,999.0,6\n",
                "SHP1,45.6,-122.5,7\n",
                "SHP_ALL_BAD,NaN,inf,1\n",
                "SHP_ALL_BAD,999.0,-inf,2\n",
            ),
        )
        .unwrap();

        let opts = Options {
            first: NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
            last: NaiveDate::from_ymd_opt(2026, 11, 10).unwrap(),
            exclude: HashSet::new(),
        };
        let feed = load(&dir, "coords", &opts).unwrap();
        assert_eq!(feed.warnings.get("stops at 0,0 (not boardable)"), Some(&7));
        let stop = |id: &str| {
            let idx = feed.stop_index[id] as usize;
            (feed.stops[idx].lat, feed.stops[idx].lon)
        };
        assert_eq!(stop("GOOD1"), (45.5, -122.6));
        assert_eq!(stop("GOOD2"), (-90.0, 180.0));
        for bad in [
            "BAD_NAN",
            "BAD_INF",
            "BAD_NEGINF",
            "BAD_RANGE_LAT",
            "BAD_RANGE_LON",
            "BAD_LOW_LAT",
            "BAD_LOW_LON",
        ] {
            assert_eq!(stop(bad), (0.0, 0.0), "{bad}");
        }

        let wanted = HashSet::from(["SHP1", "SHP_ALL_BAD"]);
        let loaded_shapes = shapes(&dir, &wanted, &HashSet::new()).unwrap();
        assert_eq!(loaded_shapes.get("SHP1").unwrap(), &[[-122.6, 45.5], [-122.5, 45.6]]);
        assert!(!loaded_shapes.contains_key("SHP_ALL_BAD"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv_record_cap_rejects_oversized_single_line_and_unclosed_quote_records() {
        let dir = std::env::temp_dir().join(format!("gtfs-csv-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let write_base = |d: &Path| {
            std::fs::write(d.join("stops.txt"), "stop_id,stop_name,stop_lat,stop_lon\nS1,One,45.5,-122.6\n").unwrap();
            std::fs::write(d.join("routes.txt"), "route_id,agency_id,route_short_name,route_type\nR1,A,1,3\n").unwrap();
            std::fs::write(d.join("trips.txt"), "route_id,service_id,trip_id\nR1,SVC,T1\n").unwrap();
            std::fs::write(
                d.join("stop_times.txt"),
                "trip_id,arrival_time,departure_time,stop_id,stop_sequence\nT1,08:00:00,08:00:00,S1,1\n",
            )
            .unwrap();
            std::fs::write(
                d.join("calendar.txt"),
                "service_id,monday,tuesday,wednesday,thursday,friday,saturday,sunday,start_date,end_date\nSVC,1,1,1,1,1,1,1,20261101,20261110\n",
            )
            .unwrap();
        };
        let opts = Options {
            first: NaiveDate::from_ymd_opt(2026, 11, 1).unwrap(),
            last: NaiveDate::from_ymd_opt(2026, 11, 10).unwrap(),
            exclude: HashSet::new(),
        };

        // 1. Single-line newline-free CSV bomb (> MAX_CSV_RECORD_BYTES) in agency.txt.
        write_base(&dir);
        let huge_line = format!(
            "agency_id,agency_name,agency_url,agency_timezone\nA,{},https://example.org,UTC\n",
            "x".repeat(1_300_000)
        );
        std::fs::write(dir.join("agency.txt"), &huge_line).unwrap();
        let err = match load(&dir, "line-bomb", &opts) {
            Ok(_) => panic!("oversized single-line CSV must fail"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("CSV record exceeds"), "expected record cap error, got: {msg}");

        // 2. Unclosed-quote multi-line CSV bomb (> MAX_CSV_RECORD_BYTES despite short lines).
        let mut quote_bomb = String::from("agency_id,agency_name,agency_url,agency_timezone\nA,\"");
        for _ in 0..1400 {
            quote_bomb.push_str(&"a".repeat(1000));
            quote_bomb.push('\n');
        }
        std::fs::write(dir.join("agency.txt"), &quote_bomb).unwrap();
        let err = match load(&dir, "quote-bomb", &opts) {
            Ok(_) => panic!("oversized unclosed-quote CSV must fail"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("CSV record exceeds"), "expected record cap error for unclosed quote, got: {msg}");

        // 3. Normal multi-row table whose total file size exceeds MAX_CSV_RECORD_BYTES (1.4 MiB) succeeds!
        std::fs::write(
            dir.join("agency.txt"),
            "agency_id,agency_name,agency_url,agency_timezone\nA,Test,https://example.org,UTC\n",
        )
        .unwrap();
        let mut big_stops = String::from("stop_id,stop_name,stop_lat,stop_lon\n");
        big_stops.push_str("S1,One,45.5,-122.6\n");
        for i in 0..25_000 {
            big_stops.push_str(&format!("STOP_{i:06},Station Number {i:06} Name Padding Here,45.5,-122.6\n"));
        }
        assert!(big_stops.len() as u64 > MAX_CSV_RECORD_BYTES);
        std::fs::write(dir.join("stops.txt"), &big_stops).unwrap();
        let ok = load(&dir, "normal-large", &opts).expect("normal >1 MiB multi-row CSV must load");
        assert!(ok.stops.len() >= 25_000);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
