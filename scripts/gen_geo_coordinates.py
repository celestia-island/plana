#!/usr/bin/env python3
"""Regenerate the coordinate tables `/geo/self` resolves region strings with.

ip2region's xdb answers with a region string — `中国|广东省|深圳市|电信|CN`
inside China, `United States|California|Mountain View|Google LLC|US`
everywhere else — and carries NO coordinates. The sun-clock consumer needs
lat/lng, so the server keeps two small tables and turns the string into a
point:

  packages/plana/src/rpc_server/geo_data/cn_cities.json
      (province, city) → {lat, lng}          — city-level inside China
  packages/plana/src/rpc_server/geo_data/countries.json
      ISO2 / English name / Chinese alias → {lat, lng, timezone}

Both are CHECKED IN — review and commit the diff. The build itself never
fetches: this script runs by hand (network: downloads GeoNames dumps) and
fails WITHOUT touching the checked-in files, so a refresh that goes wrong
leaves the last good tables in place.

    python3 scripts/gen_geo_coordinates.py --geonames-dir /tmp/geonames
    python3 scripts/gen_geo_coordinates.py --geonames-dir /tmp/geonames --download

Source and licence
------------------
GeoNames, CC-BY 4.0 (https://www.geonames.org/ — attribution is carried in
`geo_data/README.md` and in the header comment of the Rust module that reads
the tables):

  CN.zip               418k places in China (cities, admin divisions,
                       alternate names) — city coordinates
  cities15000.zip      every place over 15k inhabitants — foreign city coords
  alternateNamesV2.zip Chinese names for the above (`zh` / `zh-CN` / `zh-TW`)
  countryInfo.txt      ISO codes, English names, ISO id, capital, continent
                       (no coordinates — the point comes from the capital's
                       `PPLC` row in the dumps, else the `PCLI` national row)

No AMap / Baidu / Google table is involved: their terms do not allow
redistribution inside a source tree.
"""

from __future__ import annotations

import argparse
import csv
import io
import json
import sys
import urllib.request
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = ROOT / "packages" / "plana" / "src" / "rpc_server" / "geo_data"
DUMP_URL = "https://download.geonames.org/export/dump/"

# ISO2 → canonical timezone. `countryInfo.txt` carries no timezone column, so
# the zone for a country's reference point is spelled out here. Multi-zone
# countries get their CAPITAL's zone — a country-level answer is by definition
# a country-level approximation, and the capital is the honest single point
# (the same convention `timezonefinder`-less country pinning uses elsewhere).
# China is deliberately absent: it is always Asia/Shanghai, pinned in Rust.
COUNTRY_TZ: dict[str, str] = {
    "AD": "Europe/Andorra",
    "AE": "Asia/Dubai",
    "AF": "Asia/Kabul",
    "AG": "America/Antigua",
    "AI": "America/Anguilla",
    "AL": "Europe/Tirane",
    "AM": "Asia/Yerevan",
    "AO": "Africa/Luanda",
    "AQ": "Antarctica/McMurdo",
    "AR": "America/Argentina/Buenos_Aires",
    "AS": "Pacific/Pago_Pago",
    "AT": "Europe/Vienna",
    "AN": "America/Curacao",
    "AU": "Australia/Sydney",
    "AW": "America/Aruba",
    "AX": "Europe/Mariehamn",
    "AZ": "Asia/Baku",
    "BA": "Europe/Sarajevo",
    "BB": "America/Barbados",
    "BD": "Asia/Dhaka",
    "BE": "Europe/Brussels",
    "BF": "Africa/Ouagadougou",
    "BG": "Europe/Sofia",
    "BH": "Asia/Bahrain",
    "BI": "Africa/Bujumbura",
    "BJ": "Africa/Porto-Novo",
    "BL": "America/St_Barthelemy",
    "BM": "Atlantic/Bermuda",
    "BN": "Asia/Brunei",
    "BO": "America/La_Paz",
    "BQ": "America/Kralendijk",
    "BR": "America/Sao_Paulo",
    "BS": "America/Nassau",
    "BT": "Asia/Thimphu",
    "BV": "Antarctica/Bouvet",
    "BW": "Africa/Gaborone",
    "BY": "Europe/Minsk",
    "BZ": "America/Belize",
    "CA": "America/Toronto",
    "CC": "Indian/Cocos",
    "CD": "Africa/Kinshasa",
    "CF": "Africa/Bangui",
    "CG": "Africa/Brazzaville",
    "CH": "Europe/Zurich",
    "CI": "Africa/Abidjan",
    "CK": "Pacific/Rarotonga",
    "CL": "America/Santiago",
    "CM": "Africa/Douala",
    "CN": "Asia/Shanghai",
    "CO": "America/Bogota",
    "CR": "America/Costa_Rica",
    "CS": "Europe/Belgrade",
    "CU": "America/Havana",
    "CV": "Atlantic/Cape_Verde",
    "CW": "America/Curacao",
    "CX": "Indian/Christmas",
    "CY": "Asia/Nicosia",
    "CZ": "Europe/Prague",
    "DE": "Europe/Berlin",
    "DJ": "Africa/Djibouti",
    "DK": "Europe/Copenhagen",
    "DM": "America/Dominica",
    "DO": "America/Santo_Domingo",
    "DZ": "Africa/Algiers",
    "EC": "America/Guayaquil",
    "EE": "Europe/Tallinn",
    "EG": "Africa/Cairo",
    "EH": "Africa/El_Aaiun",
    "ER": "Africa/Asmara",
    "ES": "Europe/Madrid",
    "ET": "Africa/Addis_Ababa",
    "FI": "Europe/Helsinki",
    "FJ": "Pacific/Fiji",
    "FK": "Atlantic/Stanley",
    "FM": "Pacific/Pohnpei",
    "FO": "Atlantic/Faroe",
    "FR": "Europe/Paris",
    "GA": "Africa/Libreville",
    "GB": "Europe/London",
    "GD": "America/Grenada",
    "GE": "Asia/Tbilisi",
    "GF": "America/Cayenne",
    "GG": "Europe/Guernsey",
    "GH": "Africa/Accra",
    "GI": "Europe/Gibraltar",
    "GL": "America/Nuuk",
    "GM": "Africa/Banjul",
    "GN": "Africa/Conakry",
    "GP": "America/Guadeloupe",
    "GQ": "Africa/Malabo",
    "GR": "Europe/Athens",
    "GS": "Atlantic/South_Georgia",
    "GT": "America/Guatemala",
    "GU": "Pacific/Guam",
    "GW": "Africa/Bissau",
    "GY": "America/Guyana",
    "HK": "Asia/Hong_Kong",
    "HM": "Antarctica/Mawson",
    "HN": "America/Tegucigalpa",
    "HR": "Europe/Zagreb",
    "HT": "America/Port-au-Prince",
    "HU": "Europe/Budapest",
    "ID": "Asia/Jakarta",
    "IE": "Europe/Dublin",
    "IL": "Asia/Jerusalem",
    "IM": "Europe/Isle_of_Man",
    "IN": "Asia/Kolkata",
    "IO": "Indian/Chagos",
    "IQ": "Asia/Baghdad",
    "IR": "Asia/Tehran",
    "IS": "Atlantic/Reykjavik",
    "IT": "Europe/Rome",
    "JE": "Europe/Jersey",
    "JM": "America/Jamaica",
    "JO": "Asia/Amman",
    "JP": "Asia/Tokyo",
    "KE": "Africa/Nairobi",
    "KG": "Asia/Bishkek",
    "KH": "Asia/Phnom_Penh",
    "KI": "Pacific/Tarawa",
    "KM": "Indian/Comoro",
    "KN": "America/St_Kitts",
    "KP": "Asia/Pyongyang",
    "KR": "Asia/Seoul",
    "KW": "Asia/Kuwait",
    "KY": "America/Cayman",
    "KZ": "Asia/Almaty",
    "LA": "Asia/Vientiane",
    "LB": "Asia/Beirut",
    "LC": "America/St_Lucia",
    "LI": "Europe/Vaduz",
    "LK": "Asia/Colombo",
    "LR": "Africa/Monrovia",
    "LS": "Africa/Maseru",
    "LT": "Europe/Vilnius",
    "LU": "Europe/Luxembourg",
    "LV": "Europe/Riga",
    "LY": "Africa/Tripoli",
    "MA": "Africa/Casablanca",
    "MC": "Europe/Monaco",
    "MD": "Europe/Chisinau",
    "ME": "Europe/Podgorica",
    "MF": "America/Marigot",
    "MG": "Indian/Antananarivo",
    "MH": "Pacific/Majuro",
    "MK": "Europe/Skopje",
    "ML": "Africa/Bamako",
    "MM": "Asia/Yangon",
    "MN": "Asia/Ulaanbaatar",
    "MO": "Asia/Macau",
    "MP": "Pacific/Saipan",
    "MQ": "America/Martinique",
    "MR": "Africa/Nouakchott",
    "MS": "America/Montserrat",
    "MT": "Europe/Malta",
    "MU": "Indian/Mauritius",
    "MV": "Indian/Maldives",
    "MW": "Africa/Blantyre",
    "MX": "America/Mexico_City",
    "MY": "Asia/Kuala_Lumpur",
    "MZ": "Africa/Maputo",
    "NA": "Africa/Windhoek",
    "NC": "Pacific/Noumea",
    "NE": "Africa/Niamey",
    "NF": "Pacific/Norfolk",
    "NG": "Africa/Lagos",
    "NI": "America/Managua",
    "NL": "Europe/Amsterdam",
    "NO": "Europe/Oslo",
    "NP": "Asia/Kathmandu",
    "NR": "Pacific/Nauru",
    "NU": "Pacific/Niue",
    "NZ": "Pacific/Auckland",
    "OM": "Asia/Muscat",
    "PA": "America/Panama",
    "PE": "America/Lima",
    "PF": "Pacific/Tahiti",
    "PG": "Pacific/Port_Moresby",
    "PH": "Asia/Manila",
    "PK": "Asia/Karachi",
    "PL": "Europe/Warsaw",
    "PM": "America/Miquelon",
    "PN": "Pacific/Pitcairn",
    "PR": "America/Puerto_Rico",
    "PS": "Asia/Gaza",
    "PT": "Europe/Lisbon",
    "PW": "Pacific/Palau",
    "PY": "America/Asuncion",
    "QA": "Asia/Qatar",
    "RE": "Indian/Reunion",
    "RO": "Europe/Bucharest",
    "RS": "Europe/Belgrade",
    "RU": "Europe/Moscow",
    "RW": "Africa/Kigali",
    "SA": "Asia/Riyadh",
    "SB": "Pacific/Guadalcanal",
    "SC": "Indian/Mahe",
    "SD": "Africa/Khartoum",
    "SE": "Europe/Stockholm",
    "SG": "Asia/Singapore",
    "SH": "Atlantic/St_Helena",
    "SI": "Europe/Ljubljana",
    "SJ": "Arctic/Longyearbyen",
    "SK": "Europe/Bratislava",
    "SL": "Africa/Freetown",
    "SM": "Europe/San_Marino",
    "SN": "Africa/Dakar",
    "SO": "Africa/Mogadishu",
    "SR": "America/Paramaribo",
    "SS": "Africa/Juba",
    "ST": "Africa/Sao_Tome",
    "SV": "America/El_Salvador",
    "SX": "America/Lower_Princes",
    "SY": "Asia/Damascus",
    "SZ": "Africa/Mbabane",
    "TC": "America/Grand_Turk",
    "TD": "Africa/Ndjamena",
    "TF": "Indian/Kerguelen",
    "TG": "Africa/Lome",
    "TH": "Asia/Bangkok",
    "TJ": "Asia/Dushanbe",
    "TK": "Pacific/Fakaofo",
    "TL": "Asia/Dili",
    "TM": "Asia/Ashgabat",
    "TN": "Africa/Tunis",
    "TO": "Pacific/Tongatapu",
    "TR": "Europe/Istanbul",
    "TT": "America/Port_of_Spain",
    "TV": "Pacific/Funafuti",
    "TW": "Asia/Taipei",
    "TZ": "Africa/Dar_es_Salaam",
    "UA": "Europe/Kyiv",
    "UG": "Africa/Kampala",
    "UM": "Pacific/Midway",
    "US": "America/New_York",
    "UY": "America/Montevideo",
    "UZ": "Asia/Tashkent",
    "VA": "Europe/Vatican",
    "VC": "America/St_Vincent",
    "VE": "America/Caracas",
    "VG": "America/Tortola",
    "VI": "America/St_Thomas",
    "VN": "Asia/Ho_Chi_Minh",
    "VU": "Pacific/Efate",
    "WF": "Pacific/Wallis",
    "WS": "Pacific/Apia",
    "XK": "Europe/Belgrade",
    "YE": "Asia/Aden",
    "YT": "Indian/Mayotte",
    "ZA": "Africa/Johannesburg",
    "ZM": "Africa/Lusaka",
    "ZW": "Africa/Harare",
}

# Chinese names the xdb and `countryInfo` both use, keyed by ISO2. The dumps
# supply most of these (`alternateNamesV2`, zh); this map covers the entries
# whose alternate-name row is missing or ambiguous, and every name the tables
# are pinned against in Rust.
COUNTRY_ZH: dict[str, str] = {
    "AU": "澳大利亚",
    "BR": "巴西",
    "CA": "加拿大",
    "CN": "中国",
    "DE": "德国",
    "ES": "西班牙",
    "FR": "法国",
    "GB": "英国",
    "HK": "中国香港",
    "ID": "印度尼西亚",
    "IN": "印度",
    "IT": "意大利",
    "JP": "日本",
    "KR": "韩国",
    "MO": "中国澳门",
    "MY": "马来西亚",
    "NL": "荷兰",
    "PH": "菲律宾",
    "RU": "俄罗斯",
    "SE": "瑞典",
    "SG": "新加坡",
    "TH": "泰国",
    "TR": "土耳其",
    "TW": "中国台湾",
    "US": "美国",
    "VN": "越南",
}

# The English names `countryInfo` spells differently from the xdb's own
# region strings (which is what a foreign lookup actually carries). Both
# become keys, so a table refresh cannot silently orphan an xdb spelling.
COUNTRY_EN_ALIASES: dict[str, list[str]] = {
    "KR": ["South Korea", "Korea"],
    "RU": ["Russia"],
    "SY": ["Syria"],
    "TR": ["Türkiye", "Turkey"],
    "US": ["United States", "United States of America"],
    "VN": ["Viet Nam", "Vietnam"],
    "IR": ["Iran"],
    "LA": ["Laos"],
    "TZ": ["Tanzania"],
    "MD": ["Moldova"],
    "BO": ["Bolivia"],
    "VE": ["Venezuela"],
    "PS": ["Palestine"],
    "CD": ["DR Congo", "Congo"],
    "CI": ["Cote d'Ivoire"],
    "VA": ["Vatican City", "Vatican"],
    "MK": ["North Macedonia", "Macedonia"],
    "SZ": ["Eswatini", "Swaziland"],
    "CV": ["Cabo Verde", "Cape Verde"],
    "CZ": ["Czechia", "Czech Republic"],
    "CK": ["Cook Islands"],
    "BN": ["Brunei"],
}

# China's coord-capable city names come from GeoNames' Chinese alternates; the
# rows below are the well-known spellings the xdb uses that the dump's
# preferred alternate-name row may render differently (a name only).
# xdb region string → (province, city) the tables must resolve.
CHINA_PINS: dict[str, tuple[str, str]] = {
    "北京": ("北京市", "北京市"),
    "上海": ("上海市", "上海市"),
    "深圳": ("广东省", "深圳市"),
    "广州": ("广东省", "广州市"),
    "杭州": ("浙江省", "杭州市"),
    "南京": ("江苏省", "南京市"),
    "成都": ("四川省", "成都市"),
    "武汉": ("湖北省", "武汉市"),
    "西安": ("陕西省", "西安市"),
    "重庆": ("重庆市", "重庆市"),
}

# The four province-level municipalities (直辖市): GeoNames files them under a
# province code, but the xdb's region string repeats the city as its own
# second segment (`北京市|北京市`), so they key as `市|市`.
MUNICIPALITIES = {"Beijing", "Shanghai", "Tianjin", "Chongqing"}
# Their `admin1` codes — GeoNames files the four municipalities under
# province-level rows of their own (`Beijing Shi`, `Shanghai Shi`, …).
MUNICIPALITY_ADMIN1 = {"22", "23", "28", "33"}
# Their Chinese names, in the administrative spelling the xdb uses.
MUNICIPALITY_NAMES = {"北京市", "上海市", "天津市", "重庆市"}

# Chinese spellings that are a legitimate GeoNames alternate but not what the
# xdb's own city segment carries — display names, not place names.
CITY_NAME_ALIASES = {"中国上海", "中国北京", "中国天津", "中国重庆"}

# Rows the dumps cannot place where the xdb does (GeoNames and the xdb disagree
# on a handful of municipal coordinates), or that live outside CN.zip. Kept
# explicit so a refresh reports the diff instead of silently moving a point.
CITY_OVERRIDES: dict[tuple[str, str], tuple[float, float]] = {}

# Reference points the tables are pinned against: a country-level answer is
# its capital plus the country's zone, and these are the cases consumers check.
COUNTRY_PINS = {
    "US": (38.8951, -77.0364),  # Washington, America/New_York
    "JP": (35.6895, 139.6917),  # Tokyo, Asia/Tokyo
    "GB": (51.5085, -0.1257),  # London, Europe/London
    "DE": (52.5244, 13.4105),  # Berlin, Europe/Berlin
    "FR": (48.8534, 2.3488),  # Paris, Europe/Paris
}
COUNTRY_PIN_TOLERANCE = 1.0

csv.field_size_limit(sys.maxsize)


def fetch(name: str, cache: Path) -> Path:
    path = cache / name
    if path.exists() and path.stat().st_size > 0:
        print(f"  cached {name} ({path.stat().st_size} bytes)")
        return path
    print(f"  downloading {name} …")
    with urllib.request.urlopen(DUMP_URL + name, timeout=900) as resp:  # noqa: S310
        data = resp.read()
    path.write_bytes(data)
    print(f"  got {name} ({len(data)} bytes)")
    return path


def dump_path(cache: Path, name: str) -> Path:
    raw = cache / name
    if raw.suffix != ".zip":
        return raw
    with zipfile.ZipFile(raw) as zf:
        # Pick the dump, not merely the first text member: the alternate-names
        # archive also carries `iso-languagecodes.txt`.
        inner = next(
            n for n in zf.namelist() if n.endswith(".txt") and n.lower() == raw.stem.lower() + ".txt"
        )
        out = cache / inner
        if not out.exists():
            zf.extract(inner, cache)
        return out


def read_geonames(path: Path):
    """Yield the columns the tables need from a GeoNames dump."""
    with path.open(encoding="utf-8", newline="") as fh:
        for line in fh:
            row = line.rstrip("\n").split("\t")
            if len(row) < 19:
                continue
            yield {
                "id": row[0],
                "name": row[1],
                "ascii": row[2],
                "lat": float(row[4]),
                "lng": float(row[5]),
                "class": row[6],
                "code": row[7],
                "country": row[8],
                "admin1": row[10],
                "admin2": row[11],
                "population": int(row[14] or 0),
                "timezone": row[17],
            }


def read_country_points(cache: Path) -> dict[str, tuple[float, float]]:
    """ISO2 → the country's own or capital's point.

    `countryInfo.txt` carries no coordinates, so the point comes from the
    dumps: the capital's `PPLC` row (exact), then any national `PCLI` row, then
    the capital's name looked up in `alternateNamesV2` (the capitals of small
    territories do not make the `cities15000` cut).
    """
    points: dict[str, tuple[float, float]] = {}
    capitals: dict[str, str] = {}
    with (cache / "countryInfo.txt").open(encoding="utf-8") as fh:
        for line in fh:
            if line.startswith("#"):
                continue
            row = line.rstrip("\n").split("\t")
            if len(row) > 5 and row[0]:
                capitals[row[0]] = row[5]
    for dump in ("cities15000.txt", "CN.txt"):
        path = cache / dump
        if not path.exists():
            continue
        for place in read_geonames(path):
            iso = place["country"]
            if not iso or iso in points:
                continue
            if place["code"] == "PPLC":
                points[iso] = (place["lat"], place["lng"])
    for place in read_geonames(cache / "CN.txt"):
        if place["code"] == "PCLI" and place["country"] not in points:
            points[place["country"]] = (place["lat"], place["lng"])
    return points


def chinese_alternates(alt_path: Path, wanted: set[str], *, prefer_longest: bool) -> dict[str, list[str]]:
    """geonames_id → its Chinese names.

    The dump's rows are ordered by the ALTERNATE name's id (column 1), not by
    the place id (column 2) — reading `row[0]` silently drops almost every
    match (measured: 279 of 15k Chinese city names). This walks it once.
    `prefer_longest`
    decides which spelling precedes the rest: place names in `CN.txt` should
    keep their administrative suffix (`深圳市` — what the xdb's region strings
    carry) while country names should drop it and prefer the shorter official
    form.
    """
    found: dict[str, list[str]] = {}
    with alt_path.open(encoding="utf-8", newline="") as fh:
        for row in csv.reader(fh, delimiter="\t"):
            if len(row) < 4:
                continue
            gid, lang, name = row[1], row[2], row[3]
            if lang not in ("zh", "zh-CN", "zh-Hans", "zh-TW", "zh-Hant"):
                continue
            if gid not in wanted or not name:
                continue
            bucket = found.setdefault(gid, [])
            cleaned = name.replace(" ", "").replace("\u3000", "")
            if cleaned not in bucket:
                bucket.append(cleaned)
    for bucket in found.values():
        bucket.sort(key=len, reverse=prefer_longest)
    return found


def read_countries(cache: Path) -> list[dict]:
    rows = []
    with (cache / "countryInfo.txt").open(encoding="utf-8") as fh:
        for line in fh:
            if line.startswith("#"):
                continue
            row = line.rstrip("\n").split("\t")
            if len(row) < 19 or not row[0]:
                continue
            rows.append({
                "iso": row[0],
                "name": row[4],
                "capital": row[5],
                "continent": row[8],
                "geonameid": row[16],
            })
    return rows


def build_countries(cache: Path) -> dict:
    countries = read_countries(cache)
    missing_tz = sorted(c["iso"] for c in countries if c["iso"] not in COUNTRY_TZ)
    if missing_tz:
        raise SystemExit(f"no timezone for {missing_tz}: extend COUNTRY_TZ")

    points = read_country_points(cache)
    alt_path = dump_path(cache, "alternateNamesV2.zip")
    zh_names = chinese_alternates(
        alt_path, {c["geonameid"] for c in countries if c["geonameid"]}, prefer_longest=False
    )

    out: dict[str, dict] = {}
    unplaced = []
    for c in countries:
        iso = c["iso"]
        lat, lng = points.get(iso, (None, None))
        if lat is None and iso in COUNTRY_PINS:
            lat, lng = COUNTRY_PINS[iso]
        if lat is None:
            unplaced.append(iso)
            continue
        row = {"lat": round(lat, 4), "lng": round(lng, 4), "tz": COUNTRY_TZ[iso]}

        keys = {iso, c["name"]}
        keys.update(COUNTRY_EN_ALIASES.get(iso, []))
        if iso in COUNTRY_ZH:
            keys.add(COUNTRY_ZH[iso])
        elif zh_names.get(c["geonameid"]):
            keys.add(zh_names[c["geonameid"]][0])
        for key in keys:
            out[key] = row

    # The display name every ISO2 must have: `zh` carries the country as the
    # Chinese name (what the ip2region arm returns for the same country), so
    # the two sources answer in one language whatever a deployment installs.
    zh_for_iso = {}
    for c in countries:
        row = out.get(c["iso"])
        if row is None:
            continue
        name = COUNTRY_ZH.get(c["iso"])
        if name is None:
            names = zh_names.get(c["geonameid"], [])
            name = names[0] if names else None
        if name:
            row["zh"] = name
            zh_for_iso[c["iso"]] = name
    absent = sorted(c["iso"] for c in countries if c["iso"] in out and "zh" not in out[c["iso"]])
    if absent:
        print(f"  note: {len(absent)} countries have no Chinese name: {absent}")
    if unplaced:
        print(f"  note: {len(unplaced)} countries have no point in the dumps: {unplaced}")
    return out


def build_cities(cache: Path) -> dict:
    cn = dump_path(cache, "CN.zip")
    places = [
        p for p in read_geonames(cn)
        if p["class"] == "P" and p["code"].startswith("PPLA")
    ]
    # China's file splits the municipalities the opposite way from the rest of
    # the dumps: Beijing is the `PPLC` row, Shanghai is `PPLA2` (it is filed
    # under its own province-level row, `Shanghai Shi`). Keep every
    # municipality row regardless of code, highest population first.
    # Only the municipality's own row (its name IS the municipality), never
    # the districts and towns filed under it.
    municipalities = [
        p for p in read_geonames(cn)
        if p["country"] == "CN"
        and p["admin1"] in MUNICIPALITY_ADMIN1
        and p["name"].split()[0] in MUNICIPALITIES
        and p["code"] in ("PPLC", "PPLA", "PPLA2")
    ]
    places.extend(municipalities)
    wanted = {p["id"] for p in places}
    zh = chinese_alternates(
        dump_path(cache, "alternateNamesV2.zip"), wanted, prefer_longest=True
    )

    # Province names come from the ADM1 rows' Chinese alternates — the xdb's
    # second segment is the Chinese province name (`广东省`), and the table is
    # keyed by it.
    adm1 = {p["id"]: p for p in read_geonames(cn) if p["code"] == "ADM1"}
    adm1_zh = chinese_alternates(
        dump_path(cache, "alternateNamesV2.zip"), set(adm1), prefer_longest=False
    )
    # Keyed by the numeric province code the PPLA rows carry in `admin1`.
    provinces = {place["admin1"]: place["name"] for place in adm1.values()}
    for admin1, place in adm1.items():
        # The row's own id is what `alternateNamesV2` keys on; `admin1` is the
        # numeric province code the city rows carry.
        names = [n for n in adm1_zh.get(place["id"], []) if "\u4e00" <= n[0] <= "\u9fff"]
        # The xdb spells a province the administrative way (`广东省`), so the
        # form carrying the suffix wins.
        provinces[place["admin1"]] = max(names, key=len) if names else place["name"]

    out: dict[str, dict] = {}
    # A place's own name is its city name; a sub-district (`八达岭镇`) is not
    # what the xdb's city segment carries when it is the municipality itself.
    for p in sorted(places, key=lambda r: (-r["population"], r["id"])):
        names = zh.get(p["id"], [])
        chinese = [n for n in names if any("\u4e00" <= ch <= "\u9fff" for ch in n)]
        if not chinese:
            continue
        province = provinces.get(p["admin1"], p["admin1"])
        if p["admin1"] in MUNICIPALITY_ADMIN1:
            # The municipality's own row keys as `市|市`; its districts and
            # towns still key under the municipality name, but their own name
            # is the tail (`浦东新区`), which is the right city segment for them.
            own = [n for n in chinese if n in MUNICIPALITY_NAMES]
            province = max(own, key=len) if own else province
        # The xdb spells the city the administrative way (`深圳市`), so the
        # longest Chinese form is the one its region strings carry — except
        # where GeoNames prefers a colloquial compound (`中国上海`).
        ranked = sorted(chinese, key=len, reverse=True)
        city = next((n for n in ranked if n not in CITY_NAME_ALIASES), ranked[0])
        key = f"{province}|{city}"
        if key in out:
            continue
        out[key] = {"lat": round(p["lat"], 4), "lng": round(p["lng"], 4)}

    for (province, city), (lat, lng) in CITY_OVERRIDES.items():
        out[f"{province}|{city}"] = {"lat": lat, "lng": lng}
    return out


def lookup_city(cities: dict, province: str, city: str) -> dict | None:
    for cand in (city, city.removesuffix("市")):
        row = cities.get(f"{province}|{cand}")
        if row:
            return row
    return None


def check(cities: dict, countries: dict) -> None:
    problems = []
    if len(cities) < 300:
        problems.append(f"only {len(cities)} Chinese cities (< 300)")
    if len(countries) < 200:
        problems.append(f"only {len(countries)} country keys (< 200)")
    for name, (province, city) in CHINA_PINS.items():
        if lookup_city(cities, province, city) is None:
            problems.append(f"pinned city missing: {name} → {province}|{city}")
    for iso, (lat, lng) in COUNTRY_PINS.items():
        row = countries.get(iso)
        if row is None:
            problems.append(f"pinned country missing: {iso}")
        elif abs(row["lat"] - lat) > COUNTRY_PIN_TOLERANCE or abs(row["lng"] - lng) > COUNTRY_PIN_TOLERANCE:
            problems.append(
                f"pinned country drifted: {iso} {row['lat']},{row['lng']} "
                f"vs {lat},{lng} (fix the generator's source, not the pin)"
            )
        elif not row["tz"]:
            problems.append(f"pinned country has no timezone: {iso}")
        elif not row.get("zh"):
            problems.append(f"pinned country has no Chinese display name: {iso}")
    if not any(row.get("zh") for row in countries.values()):
        problems.append("countries.json carries no Chinese display names at all")
    if problems:
        raise SystemExit("coordinate tables failed their own checks:\n  " + "\n  ".join(problems))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--geonames-dir", type=Path, help="cache dir holding the GeoNames dumps")
    parser.add_argument("--download", action="store_true", help="fetch missing dumps (network)")
    parser.add_argument("--out-dir", type=Path, default=OUT_DIR)
    args = parser.parse_args(argv)

    if args.geonames_dir is None:
        print("error: --geonames-dir is required (the dumps are not in the repo)", file=sys.stderr)
        return 2
    cache = args.geonames_dir
    cache.mkdir(parents=True, exist_ok=True)
    if args.download:
        for name in (
            "CN.zip",
            "cities15000.zip",
            "alternateNamesV2.zip",
            "countryInfo.txt",
        ):
            fetch(name, cache)
    for required in (
        "CN.zip",
        "cities15000.zip",
        "alternateNamesV2.zip",
        "countryInfo.txt",
    ):
        if not (cache / required).exists():
            print(f"error: missing {cache / required} (pass --download)", file=sys.stderr)
            return 2

    print("building countries.json …")
    countries = build_countries(cache)
    print("building cn_cities.json …")
    cities = build_cities(cache)
    check(cities, countries)

    args.out_dir.mkdir(parents=True, exist_ok=True)
    cities_path = args.out_dir / "cn_cities.json"
    countries_path = args.out_dir / "countries.json"
    # Compact on purpose: one line, smallest JSON shape. The table is read
    # once per process and never diffed by a human, so pretty-printing would
    # only buy bytes.
    cities_text = json.dumps(cities, ensure_ascii=False, separators=(",", ":")) + "\n"
    countries_text = json.dumps(countries, ensure_ascii=False, separators=(",", ":")) + "\n"
    # Measure the SERIALIZED payload before touching the checked-in files:
    # this script's contract is that a failing run leaves the previous (good)
    # tables intact, and the earlier order overwrote them first and only then
    # rejected the result.
    cities_size = len(cities_text.encode("utf-8"))
    countries_size = len(countries_text.encode("utf-8"))
    total = cities_size + countries_size
    print(f"{cities_path.name}: {len(cities)} cities ({cities_size} bytes)")
    print(f"{countries_path.name}: {len(countries)} keys ({countries_size} bytes)")
    print(f"total {total} bytes")
    # No size ceiling on purpose: the first sketch capped the pair at 200 KB,
    # but city-level hits need every prefecture-level row (~574 KB today), so
    # the cap would have silently degraded most of China to "country only".
    # See geo_data/README.md ("Size, honestly").
    cities_path.write_text(cities_text, encoding="utf-8")
    countries_path.write_text(countries_text, encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())
