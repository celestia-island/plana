# Coordinate tables for `/geo/self`

The ip2region xdb answers with a **region string** — `中国|广东省|深圳市|电信|CN`
inside China, `United States|California|Mountain View|Google LLC|US`
elsewhere — and carries **no coordinates**. The sun-clock consumer needs a
point, so the server keeps these two tables and resolves the string against
them.

Both files are **generated assets**: they are checked in, but never edited by
hand.

| File | Keys | Value |
| --- | --- | --- |
| `cn_cities.json` | `省份\|城市` (Chinese, as the xdb spells them) | `{lat, lng}` |
| `countries.json` | ISO2, English name, and Chinese name | `{lat, lng, tz, zh}` |

`countries.json` deliberately answers **one country under several keys** (the
ISO code `US`, the English name `United States` for the ip2region arm, the
Chinese name `美国` for display) with one row, and carries the Chinese display
name in `zh` so the MaxMind arm can answer in the same language as the
ip2region arm.

## Source and licence

**GeoNames** — <https://www.geonames.org/> — licensed **CC-BY 4.0**. The tables
are derived works; attribution stays here and in the header comment of
`../geo.rs`.

| Dump | Used for |
| --- | --- |
| `CN.zip` | Chinese city coordinates (`P` class, `PPLA*`) and the PPLC city |
| `cities15000.txt` | foreign country reference points (each capital's `PPLC` row) |
| `alternateNamesV2.zip` | Chinese names (`zh`, `zh-CN`, `zh-Hans`, `zh-TW`, `zh-Hant`) |
| `countryInfo.txt` | ISO2, English names, capital names |

No AMap / Baidu / Google table is involved: their terms do not allow
redistribution inside a source tree.

## Regenerating

```bash
python3 scripts/gen_geo_coordinates.py --geonames-dir /tmp/geonames --download
```

The script downloads into the cache directory, rebuilds both tables, and
**fails without writing** when a sanity check trips (city count below 300,
country keys below 200, a pinned city or country missing/drifted). Review and
commit the diff; the build itself never fetches.

**Size, honestly.** The pair is ~574 KB (9761 city rows + 735 country keys),
not the 200 KB the first sketch assumed: the zdb region string carries
`省份|城市`, so city-level hits need every prefecture-level row, and a
300-row table places only the handful of famous ones. A 200 KB ceiling would
have silently degraded most of China to "country only", so the ceiling was
dropped in favour of correctness. Both files are `include_str!`-embedded and
parsed once per process, so the cost is binary size, not request latency.

A country's point is its **capital plus the country's zone** — a country-level
answer is a country-level approximation, and the capital is the honest single
point (the same convention used elsewhere in the family). China is the
exception: its zone is pinned to `Asia/Shanghai` and its point comes from the
city table.
