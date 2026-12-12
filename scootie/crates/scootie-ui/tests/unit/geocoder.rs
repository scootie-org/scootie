use super::*;

struct FixtureBuilder {
    strings: Vec<u8>,
}

impl FixtureBuilder {
    fn new() -> Self {
        Self {
            strings: Vec::new(),
        }
    }
    fn intern(&mut self, s: &str) -> (u32, usize) {
        let off = self.strings.len() as u32;
        self.strings.extend_from_slice(s.as_bytes());
        (off, s.len())
    }
}

fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let b = (v & 0x7F) as u8;
        v >>= 7;
        if v != 0 {
            out.push(b | 0x80);
        } else {
            out.push(b);
            break;
        }
    }
}

/// Build a small valid SMGC v1 fixture covering Berlin, München, and multi-postcode streets.
pub(crate) fn sample_geocoder_bytes() -> Vec<u8> {
    let mut fb = FixtureBuilder::new();
    let mut places = Vec::new();
    let mut aliases: Vec<(String, String, u32)> = Vec::new();
    let mut streets = Vec::new();
    let mut houses = Vec::new();

    // Place 0: Berlin (pop 3_700_000)
    let (b_off, b_len) = fb.intern("Berlin");
    let b_street_start = 0u32;
    // Street 0: Alexanderplatz (10178), 3 houses
    let (s0_no, s0_nl) = fb.intern(&normalize("Alexanderplatz"));
    let (s0_do, s0_dl) = fb.intern("Alexanderplatz");
    let (s0_po, s0_pl) = fb.intern("10178");
    let h0_off = houses.len() as u32;
    encode_varint(3, &mut houses);
    for (hn, dlat, dlon) in [("1", 0i16, 0i16), ("2", 1, 2), ("10a", -3, 4)] {
        houses.push(hn.len() as u8);
        houses.extend_from_slice(hn.as_bytes());
        houses.extend_from_slice(&dlat.to_le_bytes());
        houses.extend_from_slice(&dlon.to_le_bytes());
    }
    let h0_len = houses.len() as u32 - h0_off;
    streets.push((
        s0_no,
        s0_nl,
        s0_do,
        s0_dl,
        s0_po,
        s0_pl,
        52_521_900i32,
        13_413_200i32,
        h0_off,
        h0_len,
    ));

    // Street 1 & 2: Hauptstraße in two postcodes (tests postcode disambiguation)
    for (pc, lat_e6, lon_e6) in [
        ("10317", 52_500_000i32, 13_490_000i32),
        ("10827", 52_485_000i32, 13_355_000i32),
    ] {
        let (no, nl) = fb.intern(&normalize("Hauptstraße"));
        let (do_, dl) = fb.intern("Hauptstraße");
        let (po, pl) = fb.intern(pc);
        streets.push((no, nl, do_, dl, po, pl, lat_e6, lon_e6, 0, 0));
    }

    places.push((
        b_off,
        b_len,
        4u8,
        3_700_000u32,
        3u32,
        52_520_008i32,
        13_404_954i32,
        b_street_start,
        3u32,
    ));
    aliases.push((normalize("Berlin"), "Berlin".into(), 0));

    // Place 1: München (pop 1_500_000) with alias Munich
    let (m_off, m_len) = fb.intern("München");
    let m_street_start = 3u32;
    let (sm_no, sm_nl) = fb.intern(&normalize("Marienplatz"));
    let (sm_do, sm_dl) = fb.intern("Marienplatz");
    let (sm_po, sm_pl) = fb.intern("80331");
    let hm_off = houses.len() as u32;
    encode_varint(1, &mut houses);
    // Test abs_coords escape bit (0x80)
    houses.push(0x80 | 2);
    houses.extend_from_slice(b"99");
    houses.extend_from_slice(&48_600_000i32.to_le_bytes());
    houses.extend_from_slice(&11_900_000i32.to_le_bytes());
    let hm_len = houses.len() as u32 - hm_off;
    streets.push((
        sm_no, sm_nl, sm_do, sm_dl, sm_po, sm_pl, 48_137_430, 11_575_490, hm_off, hm_len,
    ));
    places.push((
        m_off,
        m_len,
        6u8,
        1_500_000u32,
        1u32,
        48_137_154,
        11_576_124,
        m_street_start,
        1u32,
    ));
    aliases.push((normalize("München"), "München".into(), 1));
    aliases.push((normalize("Munich"), "Munich".into(), 1));

    aliases.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)));
    let mut alias_buf = Vec::new();
    for (n, d, pidx) in &aliases {
        let (no, nl) = fb.intern(n);
        let (do_, dl) = fb.intern(d);
        alias_buf.extend_from_slice(&no.to_le_bytes());
        alias_buf.extend_from_slice(&(nl as u16).to_le_bytes());
        alias_buf.extend_from_slice(&(dl as u16).to_le_bytes());
        alias_buf.extend_from_slice(&do_.to_le_bytes());
        alias_buf.extend_from_slice(&pidx.to_le_bytes());
    }

    let mut place_buf = Vec::new();
    for (no, nl, lvl, pop, acnt, la, lo, ss, sc) in &places {
        place_buf.extend_from_slice(&no.to_le_bytes());
        place_buf.extend_from_slice(&(*nl as u16).to_le_bytes());
        place_buf.push(*lvl);
        place_buf.push(0);
        place_buf.extend_from_slice(&pop.to_le_bytes());
        place_buf.extend_from_slice(&acnt.to_le_bytes());
        place_buf.extend_from_slice(&la.to_le_bytes());
        place_buf.extend_from_slice(&lo.to_le_bytes());
        place_buf.extend_from_slice(&ss.to_le_bytes());
        place_buf.extend_from_slice(&sc.to_le_bytes());
    }

    let mut street_buf = Vec::new();
    for (no, nl, do_, dl, po, pl, la, lo, ho, hl) in &streets {
        street_buf.extend_from_slice(&no.to_le_bytes());
        street_buf.extend_from_slice(&(*nl as u16).to_le_bytes());
        street_buf.extend_from_slice(&(*dl as u16).to_le_bytes());
        street_buf.extend_from_slice(&do_.to_le_bytes());
        street_buf.extend_from_slice(&po.to_le_bytes());
        street_buf.push(*pl as u8);
        street_buf.push(0);
        street_buf.extend_from_slice(&0u16.to_le_bytes());
        street_buf.extend_from_slice(&la.to_le_bytes());
        street_buf.extend_from_slice(&lo.to_le_bytes());
        street_buf.extend_from_slice(&ho.to_le_bytes());
        street_buf.extend_from_slice(&hl.to_le_bytes());
    }

    let strings_len = fb.strings.len() as u32;
    while !fb.strings.len().is_multiple_of(4) {
        fb.strings.push(0);
    }

    let strings_off = HEADER_SIZE as u32;
    let places_off = strings_off + fb.strings.len() as u32;
    let aliases_off = places_off + place_buf.len() as u32;
    let streets_off = aliases_off + alias_buf.len() as u32;
    let houses_off = streets_off + street_buf.len() as u32;

    let mut payload = Vec::new();
    payload.extend_from_slice(&fb.strings);
    payload.extend_from_slice(&place_buf);
    payload.extend_from_slice(&alias_buf);
    payload.extend_from_slice(&street_buf);
    payload.extend_from_slice(&houses);

    let crc = crc32_ieee(&payload);
    let mut out = Vec::with_capacity(HEADER_SIZE + payload.len());
    out.extend_from_slice(MAGIC);
    for word in [
        VERSION,
        0,
        crc,
        places.len() as u32,
        aliases.len() as u32,
        streets.len() as u32,
        4u32,
        strings_off,
        strings_len,
        places_off,
        aliases_off,
        streets_off,
        houses_off,
        houses.len() as u32,
        0,
    ] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(&payload);
    out
}

#[test]
fn normalize_matches_python_fixtures() {
    let cases = [
        ("Köln", "koeln"),
        ("München", "muenchen"),
        ("Düsseldorf", "duesseldorf"),
        ("Würzburg", "wuerzburg"),
        ("Straße", "strasse"),
        ("Ärger", "aerger"),
        ("Öl", "oel"),
        ("Goethestr", "goethestrasse"),
        ("Goethestr 12", "goethestrasse 12"),
        ("Marktpl", "marktplatz"),
        ("Karl-Marx-Pl", "karl-marx-platz"),
        ("Liège", "liege"),
        ("Châtillon", "chatillon"),
        ("Île-de-France", "ile-de-france"),
        ("Côte-d'Or", "cote-dor"),
        ("Lëtzebuerg", "letzebuerg"),
        ("Œuvres", "oeuvres"),
        ("Sainte-Foy-lès-Lyon", "sainte-foy-les-lyon"),
        ("St. Pölten", "st poelten"),
        ("'s-Gravenhage", "s-gravenhage"),
    ];
    for (inp, exp) in cases {
        assert_eq!(normalize(inp), exp, "normalize({inp:?})");
    }
}

#[test]
fn binary_geocoder_prefix_queries_and_houses() {
    let gc = Geocoder::from_bytes(sample_geocoder_bytes()).expect("valid fixture");
    assert_eq!(gc.place_count(), 2);
    assert_eq!(gc.street_count(), 4);
    assert_eq!(gc.address_count(), 4);

    assert_eq!(gc.valid_city_chars(""), vec!['b', 'm']);
    assert_eq!(gc.valid_city_chars("mu"), vec!['e', 'n']); // muenchen + munich
    assert_eq!(gc.city_match_count("mu", 10), 1); // both aliases map to München!

    let munich = gc.matching_cities("muni", 8);
    assert_eq!(munich.len(), 1);
    assert_eq!(munich[0].display, "München");

    let berlin = gc.matching_cities("ber", 8);
    assert_eq!(berlin.len(), 1);
    let bid = berlin[0].place_idx;
    assert_eq!(gc.valid_street_chars(bid, ""), vec!['a', 'h']);

    let haupt = gc.matching_streets(bid, "hau", 8);
    assert_eq!(haupt.len(), 2);
    assert!(haupt.iter().all(|s| s.show_postcode));

    let alex = gc.matching_streets(bid, "alex", 8);
    assert_eq!(alex.len(), 1);
    assert!(!alex[0].show_postcode);
    let hns = gc.house_numbers(alex[0].street_idx);
    assert_eq!(hns.len(), 3);
    assert_eq!(hns[0].housenumber, "1");
    assert_eq!(hns[2].housenumber, "10a");
    assert!((hns[0].lat - 52.5219).abs() < 1e-4);

    // Absolute-coordinate escape in München
    let mp = gc.matching_streets(munich[0].place_idx, "mar", 8);
    let mp_hns = gc.house_numbers(mp[0].street_idx);
    assert_eq!(mp_hns.len(), 1);
    assert_eq!(mp_hns[0].housenumber, "99");
    assert!((mp_hns[0].lat - 48.6).abs() < 1e-5);
}

#[test]
fn rejects_corrupted_crc() {
    let mut bytes = sample_geocoder_bytes();
    *bytes.last_mut().unwrap() ^= 0x55;
    assert!(Geocoder::from_bytes(bytes).is_err());
}

#[test]
fn valid_city_chars_excludes_leading_digits_from_numbered_district_aliases() {
    let mut fb = FixtureBuilder::new();
    let (p0_off, p0_len) = fb.intern("Altstadt-Lehel");
    let (p1_off, p1_len) = fb.intern("Bezirk 1");
    let places = [
        (
            p0_off,
            p0_len,
            9u8,
            20_000u32,
            0u32,
            48_137_000i32,
            11_575_000i32,
            0u32,
            0u32,
        ),
        (
            p1_off,
            p1_len,
            9u8,
            10_000u32,
            0u32,
            48_138_000i32,
            11_576_000i32,
            0u32,
            0u32,
        ),
    ];
    let mut aliases: Vec<(String, String, u32)> = vec![
        (
            normalize("01 Altstadt-Lehel"),
            "01 Altstadt-Lehel".into(),
            0,
        ),
        (normalize("Altstadt-Lehel"), "Altstadt-Lehel".into(), 0),
        (normalize("1. Bezirk"), "1. Bezirk".into(), 1),
        (normalize("Bezirk 1"), "Bezirk 1".into(), 1),
    ];
    aliases.sort_by(|a, b| a.0.cmp(&b.0).then(a.2.cmp(&b.2)));

    let mut alias_buf = Vec::new();
    for (n, d, pidx) in &aliases {
        let (no, nl) = fb.intern(n);
        let (do_, dl) = fb.intern(d);
        alias_buf.extend_from_slice(&no.to_le_bytes());
        alias_buf.extend_from_slice(&(nl as u16).to_le_bytes());
        alias_buf.extend_from_slice(&(dl as u16).to_le_bytes());
        alias_buf.extend_from_slice(&do_.to_le_bytes());
        alias_buf.extend_from_slice(&pidx.to_le_bytes());
    }
    let mut place_buf = Vec::new();
    for (no, nl, lvl, pop, acnt, la, lo, ss, sc) in &places {
        place_buf.extend_from_slice(&no.to_le_bytes());
        place_buf.extend_from_slice(&(*nl as u16).to_le_bytes());
        place_buf.push(*lvl);
        place_buf.push(0);
        place_buf.extend_from_slice(&pop.to_le_bytes());
        place_buf.extend_from_slice(&acnt.to_le_bytes());
        place_buf.extend_from_slice(&la.to_le_bytes());
        place_buf.extend_from_slice(&lo.to_le_bytes());
        place_buf.extend_from_slice(&ss.to_le_bytes());
        place_buf.extend_from_slice(&sc.to_le_bytes());
    }

    let strings_len = fb.strings.len() as u32;
    while !fb.strings.len().is_multiple_of(4) {
        fb.strings.push(0);
    }
    let strings_off = HEADER_SIZE as u32;
    let places_off = strings_off + fb.strings.len() as u32;
    let aliases_off = places_off + place_buf.len() as u32;
    let streets_off = aliases_off + alias_buf.len() as u32;
    let houses_off = streets_off;

    let mut payload = Vec::new();
    payload.extend_from_slice(&fb.strings);
    payload.extend_from_slice(&place_buf);
    payload.extend_from_slice(&alias_buf);

    let crc = crc32_ieee(&payload);
    let mut out = Vec::with_capacity(HEADER_SIZE + payload.len());
    out.extend_from_slice(MAGIC);
    for word in [
        VERSION,
        0,
        crc,
        places.len() as u32,
        aliases.len() as u32,
        0u32,
        0u32,
        strings_off,
        strings_len,
        places_off,
        aliases_off,
        streets_off,
        houses_off,
        0u32,
        0u32,
    ] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.extend_from_slice(&payload);

    let gc = Geocoder::from_bytes(out).expect("valid fixture");
    // Leading digits '0' and '1' must never appear on the initial city wheel.
    assert_eq!(gc.valid_city_chars(""), vec!['a', 'b']);
    // Mid-name digits remain reachable after a non-empty prefix.
    assert_eq!(gc.valid_city_chars("bezirk "), vec!['1']);
}
