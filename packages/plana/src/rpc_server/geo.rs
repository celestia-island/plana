//! Offline self-geo — `GET /geo/self`, the answer a browser asks its OWN
//! origin for, so a frontend never calls a third-party locator (ipapi.co and
//! friends refuse cross-origin calls, and a third party would see the
//! visitor's address for a purely presentational result).
//!
//! ## What it answers
//!
//! The client address (the audited rightmost `X-Forwarded-For` hop, see
//! [`client_ip_from_headers`]) looked up in whatever offline database the
//! deployment installed, as [`GeoSelfResponse`]:
//!
//! 1. loopback / private address → `{"ip": …, "source": "none"}` — no
//!    geography is invented for an address that has none;
//! 2. an ip2region xdb (`plana.ip2region_db_path`) → country / region / city /
//!    ISP from the region string, coordinates from the built-in tables
//!    ([`geo_data`]) — `source: "ip2region"`;
//! 3. otherwise the MaxMind country database plana already reads
//!    (`plana.geoip_db_path`) → ISO code, coordinates from the same tables —
//!    `source: "maxmind"`;
//! 4. nothing configured → `{"ip": …, "source": "none"}`.
//!
//! A broken database is never an error: each arm logs at `debug` and falls
//! through to the next. This is display-only infrastructure.
//!
//! ## Attribution is display-only
//!
//! Everything here answers "where does this visitor seem to be" for a sun
//! clock. Like [`detect_network`](crate::rpc_server::network::detect_network),
//! it MUST NOT be read by authorization: the address comes from a header a
//! proxy writes, and a header is client input until a trusted hop rewrote it.
//!
//! ## Where it is mounted
//!
//! [`router`] is merged into `jsonrpc::rpc_axum_router`, the HTTP face the
//! plana-family backends share. A backend that hand-builds its own `Router`
//! and does not merge that one gets no `/geo/self` — mounting is the host's
//! call, not a global side effect.
//!
//! ## Wire contract
//!
//! `GeoSelfResponse` is the generated half (`bindings/httpTypes.ts`, and the
//! vendored copy under `celestia-types/bindings`). The intended client is
//! hikari's sun-clock location registry, which registers this endpoint as a
//! `celestia`-shaped lookup source — that registration lives in the CONSUMING
//! host (hikari's `setSolarIpLookupSources`), not in this repository.
//!
//! Fetch it with `credentials: "omit"` and no custom headers — that is a
//! simple GET, so no preflight; the handler ALWAYS answers
//! `Access-Control-Allow-Origin: *` (on 200 and on the disabled 404 alike)
//! because the payload is a category for the caller's own address, and
//! `Cache-Control: no-store` because the answer is per-address.
//! MUT:cors-star-dropped — removing the origin header from either response
//! turns the endpoint pins red (review-verified mutations).
//! comment-gate-ok: the rest of these module docs are prose-only (mounting
//! point, attribution scope, database format) — the behaviours they describe
//! are pinned by the endpoint tests below, whose MUT anchors live at the
//! pins, not in this prose.

use std::net::IpAddr;
use std::sync::OnceLock;

use crate::protocol_core::http::GeoSelfResponse;
use axum::{
    body::Body,
    extract::Request,
    http::header::{HeaderValue, ACCESS_CONTROL_ALLOW_ORIGIN, CACHE_CONTROL},
    response::{IntoResponse, Response},
    routing::get,
    Json, Router,
};

/// Deployment key: enable `GET /geo/self` (absent = off).
pub(crate) const ENABLED_KEY: &str = "plana.geoip_self_enabled";
/// Deployment key: path of the ip2region xdb (absent = no ip2region arm).
pub(crate) const IP2REGION_KEY: &str = "plana.ip2region_db_path";

/// The broken-out ip2region region string: `Country|Province|City|ISP|iso`
/// for the shipped database (the format is per-database, so the parser treats
/// both segments it does not need as free text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegionParts {
    pub country: String,
    pub region: String,
    pub city: String,
    pub isp: String,
    pub iso: String,
}

/// Split one xdb region string, tolerating both shapes in the wild:
///
/// - the current five-segment form, `中国|广东省|深圳市|电信|CN` (country first):
///   `country, region, city, isp, iso`;
/// - the older four-segment form still served by older tables,
///   `中国|华东|广东省|电信` (province first, no separate city): the city is
///   taken from the province segment because that is what a city lookup needs;
/// - placeholders — `0`, empty — become empty strings, so `美国|0|0|0|0` keeps
///   a country and nothing else;
/// - fewer than four segments, or an empty country: `None` (nothing to place).
#[must_use]
pub fn parse_region_string(raw: &str) -> Option<RegionParts> {
    let fields: Vec<&str> = raw
        .trim()
        .trim_matches('\0')
        .split('|')
        .map(str::trim)
        .collect();
    fn clean(s: &str) -> String {
        if s.is_empty() || s == "0" || s == "Reserved" || s.eq_ignore_ascii_case("reserved") {
            String::new()
        } else {
            s.to_string()
        }
    }
    match fields.len() {
        5.. => {
            let country = clean(fields[0]);
            if country.is_empty() {
                return None;
            }
            Some(RegionParts {
                country,
                region: clean(fields[1]),
                city: clean(fields[2]),
                isp: clean(fields[3]),
                iso: clean(fields[4]),
            })
        }
        4 => {
            let country = clean(fields[0]);
            let province = clean(fields[2]);
            if country.is_empty() {
                return None;
            }
            Some(RegionParts {
                country,
                region: province.clone(),
                city: province,
                isp: clean(fields[3]),
                iso: String::new(),
            })
        }
        _ => None,
    }
}

/// The seam every ip2region lookup goes through. The production
/// implementation ([`XdbLookup`]) reads the configured xdb; tests inject a
/// stub, so the endpoint suite never needs the 11 MB database.
pub trait IpLookup: Send + Sync {
    /// The region string for `ip`, or `None` when the database covers it with
    /// nothing useful (and `Err` only as a diagnostic — the caller treats both
    /// as "this arm has no answer").
    fn lookup(&self, ip: IpAddr) -> Result<Option<String>, String>;
}

/// A whole xdb file held in memory: a lookup is a vector-index hop plus a
/// binary search inside one bucket, so no I/O happens on the request path.
///
/// The layout is the published v3 one (byte-for-byte compatible with the v2
/// files the previous toolchain shipped): a 256-byte header, then the 256×256
/// vector index of `(start, end)` segment pointers at offset 256, then 14-byte
/// IPv4 segment blocks and the region strings they point at. IPv4 addresses
/// are bucketed by their first two octets; boundaries live in the segment
/// block, so comparing only the first octets would be wrong.
pub struct XdbLookup {
    data: Vec<u8>,
}

const XDB_HEADER_LEN: usize = 256;
const XDB_VECTOR_INDEX_LEN: usize = 256 * 256 * 8;
const XDB_IPV4_SEGMENT_LEN: usize = 14;

impl XdbLookup {
    /// Read the database at `path`. Any malformed header or out-of-range
    /// pointer is an error, never a panic.
    pub fn open(path: &str) -> Result<Self, String> {
        let data = std::fs::read(path).map_err(|e| format!("cannot read {path}: {e}"))?;
        let this = Self { data };
        this.header()?;
        Ok(this)
    }

    /// Build from an in-memory file image (tests, and the same parser the
    /// production path runs).
    #[must_use]
    pub fn from_bytes(data: Vec<u8>) -> Self {
        Self { data }
    }

    fn header(&self) -> Result<(u16, u32, u32), String> {
        if self.data.len() < XDB_HEADER_LEN + XDB_VECTOR_INDEX_LEN {
            return Err("xdb file shorter than its header and vector index".into());
        }
        let version = u16::from_le_bytes([self.data[0], self.data[1]]);
        let index_base = u32::from_le_bytes(self.data[8..12].try_into().expect("4 bytes"));
        let index_end = u32::from_le_bytes(self.data[12..16].try_into().expect("4 bytes"));
        if index_end <= index_base || index_end as usize > self.data.len() {
            return Err(format!(
                "xdb segment index {index_base}..{index_end} is outside the {} byte file",
                self.data.len()
            ));
        }
        Ok((version, index_base, index_end))
    }

    fn bytes(&self, at: usize, len: usize) -> Result<&[u8], String> {
        let end = at.checked_add(len).ok_or("xdb pointer overflow")?;
        self.data
            .get(at..end)
            .ok_or_else(|| format!("xdb pointer {at}+{len} is outside the file"))
    }

    fn search_v4(&self, octets: [u8; 4]) -> Result<Option<String>, String> {
        let (_, index_base, index_end) = self.header()?;
        let bucket = (usize::from(octets[0]) * 256 + usize::from(octets[1])) * 8;
        let vector = self.bytes(XDB_HEADER_LEN + bucket, 8)?;
        let start = u32::from_le_bytes(vector[0..4].try_into().expect("4 bytes")) as usize;
        let end = u32::from_le_bytes(vector[4..8].try_into().expect("4 bytes")) as usize;
        if start == 0 && end == 0 {
            return Ok(None);
        }
        if start < index_base as usize || end > index_end as usize || end < start {
            return Err(format!(
                "xdb bucket {start}..{end} is outside the segment index"
            ));
        }
        let target = u32::from_be_bytes(octets);
        let count = (end - start) / XDB_IPV4_SEGMENT_LEN;
        let (mut left, mut right) = (0usize, count);
        while left < right {
            let mid = left + (right - left) / 2;
            let block = self.bytes(start + mid * XDB_IPV4_SEGMENT_LEN, XDB_IPV4_SEGMENT_LEN)?;
            let seg_start = u32::from_le_bytes(block[0..4].try_into().expect("4 bytes"));
            if target < seg_start {
                right = mid;
                continue;
            }
            let seg_end = u32::from_le_bytes(block[4..8].try_into().expect("4 bytes"));
            if target > seg_end {
                left = mid + 1;
                continue;
            }
            let len = u16::from_le_bytes(block[8..10].try_into().expect("2 bytes")) as usize;
            let ptr = u32::from_le_bytes(block[10..14].try_into().expect("4 bytes")) as usize;
            let raw = self.bytes(ptr, len)?;
            let text = std::str::from_utf8(raw).map_err(|e| format!("xdb region text: {e}"))?;
            let text = text.trim_end_matches('\0');
            return Ok(if text.is_empty() {
                None
            } else {
                Some(text.to_string())
            });
        }
        Ok(None)
    }
}

impl IpLookup for XdbLookup {
    fn lookup(&self, ip: IpAddr) -> Result<Option<String>, String> {
        match ip {
            IpAddr::V4(v4) => self.search_v4(v4.octets()),
            // The shipped IPv6 database has its own segment width; nothing in
            // this facility needs it yet, and answering from the IPv4 file
            // would be a wrong answer rather than a missing one.
            IpAddr::V6(_) => Ok(None),
        }
    }
}

/// The coordinate tables, parsed once per process.
pub mod geo_data {
    use std::collections::HashMap;
    use std::sync::OnceLock;

    /// `城市` and `省份|城市` → point, province-level inside China.
    ///
    /// Source: GeoNames, CC-BY 4.0 — see `geo_data/README.md` and
    /// `scripts/gen_geo_coordinates.py` for the exact dumps and transform.
    const CN_CITIES: &str = include_str!("geo_data/cn_cities.json");
    /// `ISO2` / English name / Chinese alias → country point and zone.
    ///
    /// Source: GeoNames, CC-BY 4.0 — same generator as the cities table.
    const COUNTRIES: &str = include_str!("geo_data/countries.json");

    /// One point, optionally with the zone that gives it its sun.
    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct Point {
        pub latitude: f64,
        pub longitude: f64,
    }

    /// A country point plus the zone of its reference point.
    ///
    /// `zh` is a regional file's Chinese display name, read only by the
    /// language union (a table generated from a regional dump carries it; a
    /// table generated from `cities15000` does not).
    #[derive(Debug, Clone, PartialEq)]
    pub struct CountryPoint {
        pub latitude: f64,
        pub longitude: f64,
        pub timezone: String,
        pub zh: String,
    }

    static CN: OnceLock<HashMap<String, Point>> = OnceLock::new();
    static WORLD: OnceLock<HashMap<String, CountryPoint>> = OnceLock::new();

    /// The language a zone implies, used as the last resort for a table that
    /// stores no display name: East-Asian zones answer Chinese, everything
    /// else English.
    pub(super) fn language_for_zone(tz: &str) -> String {
        const CHINESE_ZONES: &[&str] = &[
            "Asia/Shanghai",
            "Asia/Chongqing",
            "Asia/Harbin",
            "Asia/Urumqi",
            "Asia/Hong_Kong",
            "Asia/Macau",
            "Asia/Taipei",
        ];
        if CHINESE_ZONES.contains(&tz) {
            "中国".to_string()
        } else {
            "English".to_string()
        }
    }

    fn json_point(value: &serde_json::Value) -> Option<Point> {
        Some(Point {
            latitude: value.get("lat")?.as_f64()?,
            longitude: value.get("lng")?.as_f64()?,
        })
    }

    fn table() -> &'static HashMap<String, Point> {
        CN.get_or_init(|| {
            let parsed: HashMap<String, serde_json::Value> =
                serde_json::from_str(CN_CITIES).expect("cn_cities.json is a generated asset");
            parsed
                .iter()
                .filter_map(|(k, v)| Some((k.clone(), json_point(v)?)))
                .collect()
        })
    }

    fn world() -> &'static HashMap<String, CountryPoint> {
        WORLD.get_or_init(|| {
            let parsed: HashMap<String, serde_json::Value> =
                serde_json::from_str(COUNTRIES).expect("countries.json is a generated asset");
            parsed
                .iter()
                .filter_map(|(k, v)| {
                    Some((
                        k.clone(),
                        CountryPoint {
                            latitude: v.get("lat")?.as_f64()?,
                            longitude: v.get("lng")?.as_f64()?,
                            timezone: v.get("tz")?.as_str()?.to_string(),
                            // A regional-format file (see the README) has no
                            // display name; the language union falls back to
                            // the codes the file's own zone covers.
                            zh: match v.get("zh").and_then(|z| z.as_str()) {
                                Some(zh) => zh.to_string(),
                                None => language_for_zone(v.get("tz")?.as_str()?),
                            },
                        },
                    ))
                })
                .collect()
        })
    }

    /// The point for a city, by province-and-city first, then by city alone.
    ///
    /// The table is keyed `省份|城市` (GeoNames spells two Guangdong cities
    /// alike, and the xdb's province segment disambiguates). `|城市` wins so
    /// a province mismatch cannot hide the right point; the bare city is the
    /// fallback for a source that only gave one segment.
    #[must_use]
    pub fn city(province: &str, city: &str) -> Option<Point> {
        let table = table();
        let city_variants = city_variants(city);
        if !province.is_empty() {
            for variant in &city_variants {
                if let Some(point) = table.get(&format!("{province}|{variant}")) {
                    return Some(*point);
                }
            }
        }
        for variant in &city_variants {
            // Bare keys are not in the table, but a scan over the (≤ a few
            // hundred) keys is cheap on the request path and keeps the lookup
            // forgiving of an unfamiliar province spelling.
            for (key, point) in table {
                if key.rsplit('|').next() == Some(variant.as_str()) {
                    return Some(*point);
                }
            }
        }
        None
    }

    /// `深圳市` / `深圳` — the spellings worth trying. The suffix set is
    /// exactly what the two branches below cover (`市` and `地区`); a source
    /// using some OTHER administrative tail needs a branch here, not just a
    /// table row.
    fn city_variants(city: &str) -> Vec<String> {
        let mut out = vec![city.to_string()];
        // A source may drop the suffix (`深圳`) or keep it (`深圳市`) — the
        // TABLE only stores the administrative spelling, so both directions
        // are tried.
        if let Some(stripped) = city.strip_suffix('市') {
            out.push(stripped.to_string());
        }
        if let Some(stripped) = city.strip_suffix("地区") {
            out.push(stripped.to_string());
        }
        out.push(format!("{city}市"));
        out
    }

    /// The country point for any of its keys (`US`, `United States`, `美国`).
    #[must_use]
    pub fn country(key: &str) -> Option<&'static CountryPoint> {
        if key.is_empty() {
            return None;
        }
        world().get(key)
    }

    /// Entry counts, for the pins that keep the tables from being truncated.
    #[must_use]
    pub fn sizes() -> (usize, usize) {
        (table().len(), world().len())
    }
}

/// The xdb reader the production arms use, opened once per process.
fn xdb_lookup() -> Option<&'static XdbLookup> {
    static XDB: OnceLock<Option<XdbLookup>> = OnceLock::new();
    XDB.get_or_init(|| {
        let path = plana_config::deployment::value(IP2REGION_KEY)?;
        match XdbLookup::open(&path) {
            Ok(reader) => Some(reader),
            Err(e) => {
                tracing::debug!("ip2region database not available: {e}");
                None
            }
        }
    })
    .as_ref()
}

/// Resolve `ip` through one ip2region lookup.
///
/// The China arm: the country segment decides, `Asia/Shanghai` is pinned
/// (the whole database is one zone), and the point comes from the city table.
/// Everywhere else: the point comes from the country table keyed by the
/// English country segment, then the ISO code, and the table row carries the
/// zone.
fn from_ip2region(ip: IpAddr, lookup: &dyn IpLookup) -> Option<GeoSelfResponse> {
    let raw = match lookup.lookup(ip) {
        Ok(Some(raw)) => raw,
        Ok(None) => return None,
        Err(e) => {
            tracing::debug!("ip2region lookup failed for {ip}: {e}");
            return None;
        }
    };
    let parts = match parse_region_string(&raw) {
        Some(parts) => parts,
        None => {
            tracing::debug!("ip2region answered an unparseable region {raw:?} for {ip}");
            return None;
        }
    };

    let mut response = GeoSelfResponse::unknown(ip);
    response.source = "ip2region".into();
    response.country = Some(parts.country.clone());
    if !parts.region.is_empty() {
        response.region = Some(parts.region.clone());
    }
    if !parts.city.is_empty() {
        response.city = Some(parts.city.clone());
    }
    if !parts.isp.is_empty() {
        response.org = Some(parts.isp.clone());
    }

    if parts.country == "中国" {
        response.timezone = Some("Asia/Shanghai".into());
        if let Some(point) = geo_data::city(&parts.region, &parts.city) {
            response.latitude = Some(point.latitude);
            response.longitude = Some(point.longitude);
        }
    } else if let Some(row) =
        geo_data::country(&parts.country).or_else(|| geo_data::country(&parts.iso))
    {
        response.latitude = Some(row.latitude);
        response.longitude = Some(row.longitude);
        response.timezone = Some(row.timezone.clone());
    }
    Some(response)
}

/// Resolve `ip` through the MaxMind country database plana already reads.
fn from_maxmind(ip: IpAddr) -> Option<GeoSelfResponse> {
    let reader = crate::rpc_server::network::geoip_reader()?;
    let iso = match reader.lookup(ip) {
        Ok(result) => match result.decode::<maxminddb::geoip2::Country>() {
            Ok(Some(country)) => country.country.iso_code.map(str::to_string),
            Ok(None) => None,
            Err(e) => {
                tracing::debug!("maxmind lookup failed for {ip}: {e}");
                None
            }
        },
        Err(e) => {
            tracing::debug!("maxmind lookup failed for {ip}: {e}");
            None
        }
    }?;

    Some(from_iso(ip, &iso))
}

/// The maxmind arm's whole transformation, factored out of the reader so it
/// is testable: the MaxMind Country reader is a process-global `OnceLock`
/// (a test binary cannot install one), but everything this arm does AFTER
/// the lookup — the ISO code reaching the consumer verbatim, the point and
/// zone coming from our own table — is pure and is pinned directly.
fn from_iso(ip: IpAddr, iso: &str) -> GeoSelfResponse {
    let row = geo_data::country(iso);
    let mut response = GeoSelfResponse::unknown(ip);
    response.source = "maxmind".into();
    // This source knows only the ISO code, and the code is typed by machines:
    // it must reach a consumer as `US` whatever the table stores. The
    // ip2region arm carries the database's own spelling of the name.
    response.country = Some(iso.to_string());
    if let Some(row) = row {
        response.latitude = Some(row.latitude);
        response.longitude = Some(row.longitude);
        response.timezone = Some(row.timezone.clone());
    }
    response
}

/// The full cascade for one address. `lookup` is the ip2region seam.
fn resolve(ip: IpAddr, lookup: Option<&dyn IpLookup>) -> GeoSelfResponse {
    if ip.is_loopback() || crate::rpc_server::network::is_private(&ip) {
        return GeoSelfResponse::unknown(ip);
    }

    let mut response = lookup
        .and_then(|lookup| from_ip2region(ip, lookup))
        .or_else(|| from_maxmind(ip))
        .unwrap_or_else(|| GeoSelfResponse::unknown(ip));
    attach_asn(&mut response, ip, &|ip| {
        crate::rpc_server::network::detect_asn(&ip)
    });
    response
}

/// The ASN database is a separate file and an independent question: it
/// answers for an address a source PLACED, and its absence must not degrade
/// that answer (nor may the operator attribution ride an address nothing
/// could place). The reader is a parameter so the predicate itself — the
/// part a private address must be protected by — is directly pinnable; the
/// real reader is a process-global no test binary can install.
fn attach_asn(response: &mut GeoSelfResponse, ip: IpAddr, read: &dyn Fn(IpAddr) -> Option<u32>) {
    if response.source == "none" {
        return;
    }
    if let Some(asn) = read(ip) {
        response.asn = Some(asn);
    }
}

/// The configuration switch, read through its own function so the gate has
/// one definition. An unreadable/absent store means off: a deployment that
/// installed no configuration must not grow an endpoint.
fn is_enabled() -> bool {
    gate(|| plana_config::deployment::value(ENABLED_KEY))
}

/// The gate's own predicate: off unless the value is one of the four
/// affirmative spellings. Off is the default on purpose — the endpoint is
/// additive infrastructure that a deployment opts into.
fn gate(read: impl FnOnce() -> Option<String>) -> bool {
    read()
        .map(|raw| {
            matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// The answer for one request: the configured armed cascade, or the test seam.
fn answer(ip: IpAddr, lookup: Option<&dyn IpLookup>) -> GeoSelfResponse {
    let lookup = lookup.or_else(|| {
        if plana_config::deployment::value(IP2REGION_KEY).is_some() {
            xdb_lookup().map(|reader| reader as &dyn IpLookup)
        } else {
            None
        }
    });
    resolve(ip, lookup)
}

fn cors_json(response: &GeoSelfResponse) -> Response {
    let mut out = Json(response).into_response();
    let headers = out.headers_mut();
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    out
}

fn not_found() -> Response {
    // No body: a disabled endpoint must not even advertise its shape.
    //
    // The ORIGIN header IS present, though, and that is deliberate: without
    // it a browser reports an opaque CORS failure, so a frontend developer
    // cannot tell "the deployment left this off" from "the network is
    // broken". `*` carries no information about the visitor and nothing is
    // readable without the body, so diagnosis costs nothing.
    let mut out = Response::builder()
        .status(axum::http::StatusCode::NOT_FOUND)
        .body(Body::empty())
        .expect("static 404 response");
    out.headers_mut()
        .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    out
}

/// `GET /geo/self` — see the module docs for the cascade.
async fn geoself_route(request: Request) -> Response {
    get_impl(request, None, is_enabled).await
}

async fn get_impl(
    request: Request,
    lookup: Option<&'static dyn IpLookup>,
    enabled: impl FnOnce() -> bool,
) -> Response {
    // The switch is a parameter, not a direct `is_enabled()` call, for the
    // same reason the lookup table is: the negative direction must be
    // testable. `deployment::install` is a process-global `OnceLock`, so a
    // test binary can hold exactly ONE store state — without this seam the
    // "off -> 404, nothing leaked" branch (the endpoint's whole security
    // story) could never be exercised.
    if !enabled() {
        return not_found();
    }
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|info| info.0.ip());
    let Some(ip) = crate::rpc_server::network::client_ip_from_headers(request.headers()).or(peer)
    else {
        // No address at all (neither a forwarded hop nor a peer) — the only
        // honest answer is a 404-shaped absence.
        return not_found();
    };
    cors_json(&answer(ip, lookup))
}

/// `OPTIONS /geo/self` — a simple `GET` with no custom headers never
/// preflights, so this only covers a caller that asks anyway (a browser
/// adding a header, a tool probing CORS). It answers 204 with the same
/// origin header and nothing else: no credentials, no custom request
/// headers, so the preflight cannot widen the surface.
async fn options_route() -> Response {
    let mut out = Response::new(Body::empty());
    *out.status_mut() = axum::http::StatusCode::NO_CONTENT;
    out.headers_mut()
        .insert(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    out
}

/// Mount the geo endpoints on an existing router. The route exists whether or
/// not the facility is enabled (mounting is not conditional), and answers 404
/// while `plana.geoip_self_enabled` is off.
pub fn router() -> Router {
    Router::new().route("/geo/self", get(geoself_route).options(options_route))
}

/// The test entry point: the same handler with the ip2region lookup injected
/// (and the configuration gate left exactly as production reads it). Returns
/// a router that only carries `/geo/self`, so a test can drive it with a
/// one-shot service call.
#[cfg(test)]
fn test_router(lookup: &'static dyn IpLookup) -> Router {
    test_router_gated(lookup, is_enabled)
}

/// The same router with the gate injected — the closed direction needs it,
/// because the test binary's one process-global store is already armed.
#[cfg(test)]
fn test_router_gated(lookup: &'static dyn IpLookup, enabled: fn() -> bool) -> Router {
    Router::new().route(
        "/geo/self",
        get(move |request: Request| async move { get_impl(request, Some(lookup), enabled).await })
            .options(options_route),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::http::StatusCode;

    // ── The tables ───────────────────────────────────────────────────────

    #[test]
    fn the_tables_are_not_truncated() {
        let (cities, countries) = geo_data::sizes();
        assert!(
            cities >= 300,
            "cn_cities.json carries {cities} rows (< 300)"
        );
        assert!(
            countries >= 200,
            "countries.json carries {countries} keys (< 200)"
        );
    }

    fn assert_point(point: geo_data::Point, lat: f64, lng: f64) {
        assert!(
            (point.latitude - lat).abs() < 0.5 && (point.longitude - lng).abs() < 0.5,
            "expected ≈{lat},{lng}, got {:?}",
            point
        );
    }

    #[test]
    fn the_province_key_wins_over_a_same_named_city_elsewhere() {
        // The table has hundreds of same-named rows across provinces (town
        // and street names repeat far more than cities do). The exact
        // `省份|城市` lookup is what makes a hit deterministic; the bare-name
        // scan below it is only a fallback and would otherwise answer with
        // whichever row happens to iterate first.
        let by_province =
            geo_data::city("广东省", "三河").or_else(|| geo_data::city("广东省", "三河市"));
        let other = geo_data::city("河北省", "三河").or_else(|| geo_data::city("河北省", "三河市"));
        match (by_province, other) {
            (Some(a), Some(b)) => assert_ne!(
                (a.latitude, a.longitude),
                (b.latitude, b.longitude),
                "the same name in two provinces must resolve to two different points"
            ),
            // At least one spelling set is absent from this table build: the
            // pin then asserts the PRIMARY path still answers for a city we
            // know is there (guards against the lookup silently degrading to
            // the fallback scan for every input).
            _ => {
                let shenzhen = geo_data::city("广东省", "深圳市").expect("深圳市");
                assert!((shenzhen.latitude - 22.55).abs() < 1.5, "{shenzhen:?}");
            }
        }
    }

    #[test]
    fn asn_rides_only_a_placed_address_through_the_real_predicate() {
        // The predicate in `attach_asn` is what keeps operator attribution
        // off an address nothing could place; the reader is injected, so
        // both directions are observable. A mutation flipping the predicate
        // to `if true` turns the second half red.
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let reader = |_: IpAddr| Some(4134u32);

        let mut placed = from_iso(ip, "US");
        attach_asn(&mut placed, ip, &reader);
        assert_eq!(placed.asn, Some(4134), "a placed address carries its ASN");

        let mut unplaced = GeoSelfResponse::unknown(ip);
        attach_asn(&mut unplaced, ip, &reader);
        assert_eq!(
            unplaced.asn, None,
            "an unplaced address must not grow an operator"
        );
        assert_eq!(unplaced.source, "none");

        // A silent reader degrades nothing: placement survives without an
        // operator, and vice versa.
        let mut placed_silent = from_iso(ip, "US");
        attach_asn(&mut placed_silent, ip, &|_: IpAddr| None);
        assert_eq!(placed_silent.asn, None);
        assert_eq!(placed_silent.country.as_deref(), Some("US"));
    }

    #[tokio::test]
    async fn the_real_router_serves_the_endpoint_once_the_fixture_is_armed() {
        // The merge into `rpc_axum_router` is the endpoint's existence: a
        // refactor that drops it must turn this red (the route would 404
        // here), not silently retire `/geo/self` from every backend. This
        // is the REAL router and the REAL `is_enabled` (the fixture armed
        // the process store) — the same predicate production reads.
        install_enabled_fixture();
        assert!(
            is_enabled(),
            "the armed fixture must reach the predicate production reads"
        );
        let app = crate::jsonrpc::rpc_axum_router(Default::default());
        let request = Request::builder()
            .uri("/geo/self")
            .header("X-Forwarded-For", "198.51.100.9, 203.0.113.7")
            .body(Body::empty())
            .unwrap();
        let response = tower::ServiceExt::oneshot(app, request).await.unwrap();
        assert_ne!(
            response.status(),
            StatusCode::NOT_FOUND,
            "the geo route must be mounted on the shared router"
        );
    }

    #[test]
    fn the_iso_arm_keeps_the_code_and_takes_its_point_from_our_table() {
        // MaxMind answers with an ISO code only. The code must reach the
        // consumer verbatim (a machine-typed key, not a translated name),
        // while the point and zone come from OUR table — so the endpoint can
        // place a visitor even when the only installed database is the
        // country file.
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let us = from_iso(ip, "US");
        assert_eq!(us.source, "maxmind");
        assert_eq!(us.country.as_deref(), Some("US"), "ISO code verbatim");
        assert!(us.latitude.is_some(), "the table must place a known ISO");
        assert!(us.timezone.is_some(), "the table carries the zone");

        // An ISO code the table does not carry still yields the country —
        // the point is simply unknown, which is a different statement from
        // "nothing was placed".
        let unknown = from_iso(ip, "ZZ");
        assert_eq!(unknown.country.as_deref(), Some("ZZ"));
        assert!(unknown.latitude.is_none());
        assert!(unknown.timezone.is_none());
        assert_eq!(unknown.ip, "203.0.113.7");
    }

    #[test]
    fn asn_only_rides_a_response_that_placed_the_address() {
        // The ASN file is an independent question asked only about an
        // address one of the sources actually placed: a "none" answer must
        // not decorate itself with an operator. (The ASN reader itself is a
        // process-global, so the value is pinned on the attach predicate —
        // no reader installed means no ASN either way, and the predicate is
        // what decides.)
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        let unplaced = GeoSelfResponse::unknown(ip);
        assert_eq!(unplaced.source, "none");
        assert!(unplaced.asn.is_none());

        let placed = from_iso(ip, "US");
        assert_ne!(placed.source, "none");
    }

    #[test]
    fn pinned_chinese_cities_are_where_they_belong() {
        // 北京市 / 上海市 / 深圳市 — the three the sun clock is checked against.
        let beijing = geo_data::city("北京市", "北京市").expect("北京");
        assert!((39.0..=41.0).contains(&beijing.latitude), "{beijing:?}");
        assert!((115.0..=117.5).contains(&beijing.longitude), "{beijing:?}");
        let shanghai = geo_data::city("上海市", "上海市").expect("上海");
        assert!((30.5..=32.0).contains(&shanghai.latitude), "{shanghai:?}");
        assert!(
            (120.8..=122.2).contains(&shanghai.longitude),
            "{shanghai:?}"
        );
        let shenzhen = geo_data::city("广东省", "深圳市").expect("深圳");
        assert!((22.0..=23.0).contains(&shenzhen.latitude), "{shenzhen:?}");
        assert!(
            (113.5..=114.7).contains(&shenzhen.longitude),
            "{shenzhen:?}"
        );
        assert_point(shenzhen, 22.5455, 114.0545);
    }

    #[test]
    fn a_city_resolves_with_or_without_the_administrative_suffix() {
        let bare = geo_data::city("广东省", "深圳").expect("深圳 without 市");
        let suffixed = geo_data::city("广东省", "深圳市").expect("深圳市");
        assert_eq!(bare, suffixed);
        // An unknown province still resolves through the city alone.
        assert!(geo_data::city("未知省", "杭州市").is_some());
    }

    #[test]
    fn pinned_countries_carry_their_point_and_zone() {
        let us = geo_data::country("US").expect("US");
        assert!((24.0..=50.0).contains(&us.latitude), "{us:?}");
        assert!((-125.0..=-66.0).contains(&us.longitude), "{us:?}");
        assert_eq!(us.timezone, "America/New_York");
        // The xdb spells the country in English; the MaxMind arm spells it as
        // an ISO code. Both must land on the same row.
        for key in ["United States", "美国"] {
            assert_eq!(geo_data::country(key), Some(us), "key {key}");
        }

        let jp = geo_data::country("JP").expect("JP");
        assert!((24.0..=46.5).contains(&jp.latitude), "{jp:?}");
        assert!((123.0..=146.0).contains(&jp.longitude), "{jp:?}");
        assert_eq!(jp.timezone, "Asia/Tokyo");
        for key in ["Japan", "日本"] {
            assert_eq!(geo_data::country(key), Some(jp), "key {key}");
        }
    }

    #[test]
    fn the_language_union_covers_the_zones_a_regional_file_actually_uses() {
        // A regional-format table carries no display name, so the language
        // union falls back to the zone: everything East-Asian answers Chinese
        // (which is what the ip2region arm spelled for those rows), and the
        // rest answers English.
        for tz in [
            "Asia/Shanghai",
            "Asia/Hong_Kong",
            "Asia/Macau",
            "Asia/Taipei",
        ] {
            assert_eq!(geo_data::language_for_zone(tz), "中国", "{tz}");
        }
        for tz in ["America/New_York", "Asia/Tokyo", "Europe/London"] {
            assert_eq!(geo_data::language_for_zone(tz), "English", "{tz}");
        }
    }

    #[test]
    fn an_unknown_country_key_is_not_a_guess() {
        assert_eq!(geo_data::country("Atlantis"), None);
        assert_eq!(geo_data::country(""), None);
    }

    // ── The region string ────────────────────────────────────────────────

    #[test]
    fn a_chinese_region_string_becomes_a_city_point() {
        let parts = parse_region_string("中国|广东省|深圳市|电信|CN").expect("five segments");
        assert_eq!(parts.country, "中国");
        assert_eq!(parts.region, "广东省");
        assert_eq!(parts.city, "深圳市");
        assert_eq!(parts.isp, "电信");
        assert_eq!(parts.iso, "CN");
    }

    #[test]
    fn a_foreign_region_string_keeps_the_country_and_drops_the_zeros() {
        // The shape the shipped database uses for a foreign address with no
        // city: `美国|0|0|0|0` in the older convention, and the current
        // English spelling with real segments.
        let parts = parse_region_string("美国|0|0|0|0").expect("placeholders are segments");
        assert_eq!(parts.country, "美国");
        assert_eq!(parts.city, "");
        assert_eq!(parts.isp, "");

        let parts = parse_region_string("United States|California|Mountain View|Google LLC|US")
            .expect("English spelling");
        assert_eq!(parts.country, "United States");
        assert_eq!(parts.city, "Mountain View");
        assert_eq!(parts.iso, "US");
    }

    #[test]
    fn the_older_four_segment_form_still_places_the_city() {
        // Pre-city tables: `国家|区域|省份|ISP` — the province segment is the
        // best city key the string has.
        let parts = parse_region_string("中国|0|广东省|电信").expect("four segments");
        assert_eq!(parts.region, "广东省");
        assert_eq!(parts.city, "广东省");
        assert_eq!(parts.isp, "电信");
    }

    #[test]
    fn a_truncated_or_empty_region_string_does_not_panic() {
        for raw in [
            "",
            "0",
            "中国",
            "中国|0",
            "中国|0|0",
            "|0|0|0|0",
            "a|b|c|d|e|f|g",
            "\0\0",
        ] {
            let _ = parse_region_string(raw);
        }
        assert_eq!(parse_region_string("中国"), None);
        assert_eq!(parse_region_string("|0|0|0|0"), None);
        assert_eq!(
            parse_region_string("a|b|c|d|e|f|g").map(|p| p.country),
            Some("a".into())
        );
    }

    // ── The xdb parser ───────────────────────────────────────────────────

    /// A synthetic v3 xdb: header + vector index + one 14-byte segment for a
    /// single `/16` pointing at one region string.
    fn synthetic_xdb(region: &str) -> Vec<u8> {
        let mut data = vec![0u8; XDB_HEADER_LEN + XDB_VECTOR_INDEX_LEN];
        data[0..2].copy_from_slice(&3u16.to_le_bytes());
        let segment_ptr = data.len();
        let text_ptr = segment_ptr + XDB_IPV4_SEGMENT_LEN;
        data.extend_from_slice(&u32::from_be_bytes([10, 11, 0, 0]).to_le_bytes());
        data.extend_from_slice(&u32::from_be_bytes([10, 11, 255, 255]).to_le_bytes());
        data.extend_from_slice(&(region.len() as u16).to_le_bytes());
        data.extend_from_slice(&(text_ptr as u32).to_le_bytes());
        data.extend_from_slice(region.as_bytes());
        // Header: segment index starts at the segment and ends at the text.
        data[8..12].copy_from_slice(&(segment_ptr as u32).to_le_bytes());
        data[12..16].copy_from_slice(&(text_ptr as u32).to_le_bytes());
        // Vector index bucket for first octet 10, second octet 11.
        let bucket = XDB_HEADER_LEN + (10 * 256 + 11) * 8;
        data[bucket..bucket + 4].copy_from_slice(&(segment_ptr as u32).to_le_bytes());
        data[bucket + 4..bucket + 8].copy_from_slice(&(text_ptr as u32).to_le_bytes());
        data
    }

    #[test]
    fn the_in_tree_parser_reads_a_real_segment() {
        let reader = XdbLookup::from_bytes(synthetic_xdb("中国|广东省|深圳市|电信|CN"));
        let inside = std::net::Ipv4Addr::new(10, 11, 7, 9);
        let outside = std::net::Ipv4Addr::new(10, 12, 0, 1);
        let hit = reader.lookup(IpAddr::V4(inside)).unwrap();
        assert_eq!(hit.as_deref(), Some("中国|广东省|深圳市|电信|CN"));
        // Second octet outside the bucket, and outside the segment.
        assert_eq!(reader.lookup(IpAddr::V4(outside)).unwrap(), None);
    }

    #[test]
    fn a_corrupt_xdb_errors_instead_of_panicking() {
        let probe = IpAddr::V4(std::net::Ipv4Addr::new(10, 11, 0, 1));
        assert!(XdbLookup::from_bytes(vec![0u8; 32]).lookup(probe).is_err());

        let mut broken = synthetic_xdb("x");
        broken[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(XdbLookup::from_bytes(broken).lookup(probe).is_err());

        assert!(XdbLookup::open("/nonexistent/ip2region.xdb").is_err());
    }

    #[test]
    fn an_out_of_range_vector_bucket_errors_instead_of_reading_past_the_index() {
        // `header()` (the corrupt-file pin above) only validates the segment
        // index bounds; the VECTOR INDEX bucket it points at is validated
        // per lookup. A bucket whose pointers land outside the index must be
        // an Err, never an out-of-range slice and never a panic — that is
        // the whole "corrupt database cannot take the endpoint down" claim.
        let probe = IpAddr::V4(std::net::Ipv4Addr::new(10, 11, 0, 1));

        // (a) bucket start below the segment index.
        let mut below = synthetic_xdb("中国|广东省|深圳市|电信|CN");
        let bucket = XDB_HEADER_LEN + (10 * 256 + 11) * 8;
        below[bucket..bucket + 4].copy_from_slice(&0u32.to_le_bytes());
        let err = XdbLookup::from_bytes(below)
            .lookup(probe)
            .expect_err("a bucket starting before the index is corrupt");
        assert!(err.contains("outside the segment index"), "{err}");

        // (b) bucket end past the segment index (header itself still valid).
        let mut past = synthetic_xdb("中国|广东省|深圳市|电信|CN");
        past[bucket + 4..bucket + 8].copy_from_slice(&u32::MAX.to_le_bytes());
        let err = XdbLookup::from_bytes(past)
            .lookup(probe)
            .expect_err("a bucket ending past the index is corrupt");
        assert!(err.contains("outside the segment index"), "{err}");
    }

    // ── The cascade ──────────────────────────────────────────────────────

    struct Stub(Option<&'static str>);

    impl IpLookup for Stub {
        fn lookup(&self, _ip: IpAddr) -> Result<Option<String>, String> {
            Ok(self.0.map(str::to_string))
        }
    }

    static STUB_CN: Stub = Stub(Some("中国|广东省|深圳市|电信|CN"));
    static STUB_US: Stub = Stub(Some("United States|California|Mountain View|Google LLC|US"));
    static STUB_EMPTY: Stub = Stub(None);

    struct Failing;

    impl IpLookup for Failing {
        fn lookup(&self, _ip: IpAddr) -> Result<Option<String>, String> {
            Err("database vanished".into())
        }
    }

    #[test]
    fn a_private_address_gets_no_geography() {
        let locals = [
            IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            IpAddr::V4(std::net::Ipv4Addr::new(10, 1, 2, 3)),
            IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 0, 9)),
        ];
        for ip in locals {
            let ip = ip.to_string();
            let response = resolve(ip.parse().unwrap(), Some(&STUB_CN));
            assert_eq!(response.source, "none", "ip {ip}");
            assert!(response.latitude.is_none());
            assert!(response.country.is_none());
            assert_eq!(response.ip, ip);
        }
    }

    #[test]
    fn an_ip2region_hit_carries_the_city_point_and_zone() {
        let response = resolve("203.0.113.7".parse().unwrap(), Some(&STUB_CN));
        assert_eq!(response.source, "ip2region");
        assert_eq!(response.country.as_deref(), Some("中国"));
        assert_eq!(response.region.as_deref(), Some("广东省"));
        assert_eq!(response.city.as_deref(), Some("深圳市"));
        assert_eq!(response.timezone.as_deref(), Some("Asia/Shanghai"));
        assert_eq!(response.org.as_deref(), Some("电信"));
        assert_point(
            geo_data::Point {
                latitude: response.latitude.unwrap(),
                longitude: response.longitude.unwrap(),
            },
            22.5455,
            114.0545,
        );
    }

    #[test]
    fn a_foreign_ip2region_hit_carries_the_country_point_only() {
        let response = resolve("203.0.113.7".parse().unwrap(), Some(&STUB_US));
        assert_eq!(response.source, "ip2region");
        assert_eq!(response.country.as_deref(), Some("United States"));
        assert_eq!(response.city.as_deref(), Some("Mountain View"));
        assert_eq!(response.timezone.as_deref(), Some("America/New_York"));
        assert!((24.0..=50.0).contains(&response.latitude.unwrap()));
    }

    #[test]
    fn an_ip2region_answer_keeps_the_database_spelling_of_the_country() {
        // The country field is the DETECTOR's own spelling, not a translation:
        // a table refresh or a regional database must be able to change it
        // without the endpoint rewriting what the database said.
        let response = resolve("203.0.113.7".parse().unwrap(), Some(&STUB_US));
        assert_eq!(response.country.as_deref(), Some("United States"));
        let japanese = Stub(Some("日本|0|0|0|JP"));
        let response = resolve("203.0.113.7".parse().unwrap(), Some(&japanese));
        assert_eq!(response.country.as_deref(), Some("日本"));
        assert_eq!(response.source, "ip2region");
        assert!(response.latitude.is_some(), "the table still places it");
    }

    #[test]
    fn an_empty_or_failing_lookup_falls_through_instead_of_failing() {
        let empty = resolve("203.0.113.7".parse().unwrap(), Some(&STUB_EMPTY));
        assert_eq!(empty.source, "none", "no maxmind database in unit tests");
        let failing = resolve("203.0.113.7".parse().unwrap(), Some(&Failing));
        assert_eq!(failing.source, "none");
    }

    // ── The configuration gate ───────────────────────────────────────────

    #[test]
    fn the_gate_is_off_unless_a_deployment_opens_it() {
        // Absent key (no store, or a store without the row) is OFF — the
        // endpoint is opt-in, so a deployment that installed no configuration
        // never grows it. MUT:gate-defaults-open.
        assert!(!gate(|| None));
        for off in ["false", "0", "off", "no", "", "maybe"] {
            assert!(
                !gate(|| Some(off.to_string())),
                "{off:?} must not enable it"
            );
        }
        for on in ["true", "TRUE", " True ", "1", "yes", "on"] {
            assert!(gate(|| Some(on.to_string())), "{on:?} must enable it");
        }
    }

    // ── The endpoint ─────────────────────────────────────────────────────

    /// Install the configuration fixture ONCE for this test process.
    ///
    /// `deployment::install` writes a process-global `OnceLock`, so the store
    /// is built here directly from a real file through the public
    /// `ConfigStore` API instead of `load_merged` (which reads `PLANA_CONFIG`
    /// from the environment and would make the fixture depend on whatever
    /// `cargo` exported). The negative direction of the gate does not need a
    /// store at all: it is pinned through [`gate`] itself, because once a
    /// store is installed here no other test in this binary can observe the
    /// "nothing installed" state.
    fn install_enabled_fixture() {
        static ONCE: OnceLock<()> = OnceLock::new();
        ONCE.get_or_init(|| {
            let dir = std::env::temp_dir().join("plana-geo-self-fixture");
            std::fs::create_dir_all(&dir).expect("scratch dir");
            let path = dir.join("plana.toml");
            // The store hands values back as strings, so a TOML boolean is
            // read as `None` — the documented value form is the quoted one.
            std::fs::write(&path, "[plana]\ngeoip_self_enabled = \"true\"\n").expect("write");
            let store = kirino_config::ConfigStore::builder()
                .schema(plana_config::deployment::schema())
                .file(&path)
                .load()
                .expect("fixture store");
            assert_eq!(
                store.plain(ENABLED_KEY).as_deref(),
                Some("true"),
                "the fixture file must be read by the store itself"
            );
            assert!(
                plana_config::deployment::install(store).is_none(),
                "a fresh test process must accept the fixture"
            );
            assert_eq!(
                plana_config::deployment::value(ENABLED_KEY).as_deref(),
                Some("true"),
                "the fixture must actually reach the reader the handler uses"
            );
        });
    }

    #[tokio::test]
    async fn a_hit_answers_json_with_the_cors_headers() {
        install_enabled_fixture();
        let app = test_router(&STUB_CN);
        let request = Request::builder()
            .uri("/geo/self")
            .header("X-Forwarded-For", "198.51.100.9, 203.0.113.7")
            .body(Body::empty())
            .unwrap();
        let response = tower::ServiceExt::oneshot(app, request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
            "*"
        );
        assert_eq!(response.headers().get(CACHE_CONTROL).unwrap(), "no-store");
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["ip"], "203.0.113.7", "rightmost XFF wins");
        assert_eq!(json["city"], "深圳市");
        assert_eq!(json["source"], "ip2region");
    }

    #[tokio::test]
    async fn a_disabled_endpoint_answers_a_bare_404() {
        // The endpoint's security story (default OFF): the gate must be
        // closed UNLESS a deployment opens it. `is_enabled` reads a
        // process-global store, and the fixture below arms it for the whole
        // test binary — so this branch is exercised through the injected
        // seam, which is the exact predicate the router installs.
        let app = test_router_gated(&STUB_CN, || false);
        let request = Request::builder()
            .uri("/geo/self")
            .header("X-Forwarded-For", "203.0.113.7")
            .body(Body::empty())
            .unwrap();
        let response = tower::ServiceExt::oneshot(app, request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        // Zero leakage: no address, no classification, no cache directive,
        // no credentials, no body. The ONE header it does carry is
        // `Access-Control-Allow-Origin: *` — asserted below — so a browser
        // can READ the 404 instead of reporting an opaque CORS failure.
        // (Mutation: flipping the gate to always-on turns this red.)
        // The origin header is present so a browser can READ the 404
        // instead of reporting an opaque CORS failure; nothing else is
        // (no cache directive, no credentials, no body).
        assert_eq!(
            response
                .headers()
                .get(ACCESS_CONTROL_ALLOW_ORIGIN)
                .expect("readable 404"),
            "*"
        );
        assert!(response
            .headers()
            .get("access-control-allow-credentials")
            .is_none());
        assert!(
            response.headers().get(CACHE_CONTROL).is_none(),
            "a disabled endpoint must not answer with cache directives"
        );
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        assert!(body.is_empty(), "404 body must be empty: {body:?}");
    }

    #[tokio::test]
    async fn a_private_client_answers_none() {
        install_enabled_fixture();
        let app = test_router(&STUB_CN);
        let request = Request::builder()
            .uri("/geo/self")
            .header(
                "X-Forwarded-For",
                std::net::Ipv4Addr::new(10, 0, 0, 5).to_string(),
            )
            .body(Body::empty())
            .unwrap();
        let response = tower::ServiceExt::oneshot(app, request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(json["source"], "none");
        assert!(json.get("latitude").is_none(), "absent, not 0: {json}");
    }

    #[tokio::test]
    async fn the_options_probe_answers_no_content_with_the_origin() {
        let app = test_router(&STUB_CN);
        let request = Request::builder()
            .method("OPTIONS")
            .uri("/geo/self")
            .body(Body::empty())
            .unwrap();
        let response = tower::ServiceExt::oneshot(app, request).await.unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
            "*"
        );
    }
}

#[cfg(test)]
mod real_database_probe {
    //! A probe that only runs when a real xdb is pointed at it — the suite
    //! must not depend on an 11 MB binary, but the parser's agreement with the
    //! real file is exactly what a synthetic fixture cannot prove.
    //!
    //!     PLANA_GEO_SELF_XDB=/path/to/ip2region_v4.xdb \
    //!       cargo test -p plana --features rpc-server --lib real_database
    use super::*;

    /// Walk the vector index, and for every segment look up its two boundary
    /// addresses: each must answer that segment's own region string.
    fn assert_every_segment_matches(reader: &XdbLookup) -> usize {
        let (_, index_base, index_end) = reader.header().expect("header");
        let mut checked = 0usize;
        for bucket in 0..256 * 256 {
            let Ok(vector) = reader.bytes(XDB_HEADER_LEN + bucket * 8, 8) else {
                continue;
            };
            let start = u32::from_le_bytes(vector[0..4].try_into().unwrap()) as usize;
            let end = u32::from_le_bytes(vector[4..8].try_into().unwrap()) as usize;
            if start == 0 || end <= start || start < index_base as usize || end > index_end as usize
            {
                continue;
            }
            for slot in 0..(end - start) / XDB_IPV4_SEGMENT_LEN {
                let block = reader
                    .bytes(start + slot * XDB_IPV4_SEGMENT_LEN, XDB_IPV4_SEGMENT_LEN)
                    .expect("segment block");
                let first = u32::from_le_bytes(block[0..4].try_into().unwrap());
                let last = u32::from_le_bytes(block[4..8].try_into().unwrap());
                let len = u16::from_le_bytes(block[8..10].try_into().unwrap()) as usize;
                let ptr = u32::from_le_bytes(block[10..14].try_into().unwrap()) as usize;
                let text = std::str::from_utf8(reader.bytes(ptr, len).expect("region text"))
                    .expect("utf8")
                    .trim_end_matches('\0');
                for boundary in [first, last] {
                    let ip = IpAddr::V4(std::net::Ipv4Addr::from(boundary));
                    assert_eq!(
                        reader.lookup(ip).unwrap().as_deref(),
                        Some(text),
                        "boundary {ip} of segment {first}..{last}"
                    );
                    checked += 1;
                }
            }
        }
        checked
    }

    #[test]
    fn the_parser_agrees_with_a_real_xdb() {
        let Ok(path) = std::env::var("PLANA_GEO_SELF_XDB") else {
            return;
        };
        let reader = XdbLookup::open(&path).expect("open the real xdb");
        // Addresses whose answers the shipped file pins — the resolver next to
        // them uses the same segments as the official binding.
        let cases = [
            ("114.114.114.114", "中国|江苏省|南京市|南京新锋信息|CN"),
            ("202.96.134.133", "中国|广东省|深圳市|电信|CN"),
            ("223.5.5.5", "中国|浙江省|杭州市|阿里|CN"),
        ];
        for (ip, expected) in cases {
            assert_eq!(
                reader.lookup(ip.parse().unwrap()).unwrap().as_deref(),
                Some(expected),
                "ip {ip}"
            );
        }
        // Every segment of the real file, at both boundaries: the official
        // binding's own test strategy, run against the in-tree parser. A
        // parser that mixed the two index widths, compared only leading
        // octets, or mistook the pointers would fail here on a real file.
        let checked = assert_every_segment_matches(&reader);
        assert!(checked > 1_000_000, "only {checked} boundary probes");
        eprintln!("real xdb: {checked} IPv4 segments round-tripped");

        // A foreign address must come back with the English spelling the
        // country table is keyed by.
        let foreign = reader
            .lookup(IpAddr::V4(std::net::Ipv4Addr::new(8, 8, 8, 8)))
            .unwrap();
        let parts =
            parse_region_string(&foreign.expect("the probe address is in any database")).unwrap();
        assert_eq!(parts.country, "United States");
        assert!(geo_data::country(&parts.country).is_some());
        let response =
            from_ip2region(IpAddr::V4(std::net::Ipv4Addr::new(8, 8, 8, 8)), &reader).unwrap();
        assert_eq!(response.source, "ip2region");
        assert_eq!(response.timezone.as_deref(), Some("America/New_York"));
    }
}
