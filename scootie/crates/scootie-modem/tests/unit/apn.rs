use super::*;

const DB: &str = r#"<?xml version="1.0"?>
<serviceproviders>
  <country code="ee">
    <serviceprovider>
      <name>Test EE</name>
      <gsm>
        <network-id mcc="248" mnc="01" />
        <apn value="internet.ee" username="u" password="p" />
        <apn value="backup.ee" />
      </gsm>
    </serviceprovider>
  </country>
  <country code="us">
    <serviceprovider>
      <name>Test US</name>
      <gsm>
        <network-id mcc="310" mnc="260" />
        <apn value="epc.tmobile.com" />
      </gsm>
      <cdma>
        <network-id mcc="310" mnc="999" />
        <apn value="cdma-only" />
      </cdma>
    </serviceprovider>
  </country>
</serviceproviders>"#;

#[test]
fn lookup_by_two_digit_mnc_and_imsi_prefix() {
    let db = ProviderDb::from_xml(DB);
    assert_eq!(db.entries.len(), 2, "cdma ignored, second apn kept");
    let cfg = db.lookup("24801").expect("known plmn");
    assert_eq!(cfg.apn, "internet.ee");
    assert_eq!(cfg.username, "u");
    assert_eq!(cfg.password, "p");
    // An IMSI is accepted as the key too.
    assert_eq!(
        db.lookup("248011234567890").expect("imsi").apn,
        "internet.ee"
    );
}

#[test]
fn lookup_three_digit_mnc() {
    let db = ProviderDb::from_xml(DB);
    assert_eq!(
        db.lookup("310260").expect("t-mobile").apn,
        "epc.tmobile.com"
    );
}

#[test]
fn unknown_plmn_is_none_and_cdma_is_not_used() {
    let db = ProviderDb::from_xml(DB);
    assert!(db.lookup("23201").is_none());
    assert!(db.lookup("310999").is_none());
    assert!(db.lookup("").is_none());
}

#[test]
fn explicit_settings_win_over_the_database() {
    let db = ProviderDb::from_xml(DB);
    let settings = Config {
        apn: "manual.apn".into(),
        ..Config::default()
    };
    assert_eq!(
        desired_config(&settings, Some(&db), "24801").apn,
        "manual.apn"
    );
    assert_eq!(
        desired_config(&Config::default(), Some(&db), "24801").apn,
        "internet.ee"
    );
    assert!(desired_config(&Config::default(), None, "24801").is_empty());
}

#[test]
fn malformed_xml_yields_an_empty_database() {
    let db = ProviderDb::from_xml("<serviceproviders><country><gsm><network-id mcc=");
    assert!(db.is_empty());
}

#[test]
fn every_network_id_uses_the_same_first_apn_without_leaking_to_other_providers() {
    let db = ProviderDb::from_xml(
        r#"
            <serviceproviders><gsm>
                <network-id mcc="262" mnc="01"/>
                <network-id mcc="262" mnc="06"/>
                <network-id mcc="262" mnc="78"/>
                <network-id mcc="262" mnc="01"/>
                <network-id mcc="invalid" mnc="06"/>
                <apn value="internet.primary"/>
                <apn value="internet.backup"/>
            </gsm><gsm>
                <network-id mcc="262" mnc="99"/>
                <apn value="different.operator"/>
            </gsm><gsm><apn value="no.network"/></gsm>
            <cdma><network-id mcc="262" mnc="98"/><apn value="cdma"/></cdma>
            </serviceproviders>"#,
    );
    assert_eq!(db.entries.len(), 4);
    for plmn in ["26201", "26206", "26278"] {
        assert_eq!(db.lookup(plmn).unwrap().apn, "internet.primary", "{plmn}");
    }
    assert_eq!(db.lookup("26299").unwrap().apn, "different.operator");
    assert!(db.lookup("26298").is_none());
}

#[test]
fn comments_do_not_hide_following_provider_or_inject_commented_entries() {
    let db = ProviderDb::from_xml(
        r#"
            <!-- leading comment -->
            <gsm><network-id mcc="262" mnc="07"/>
            <!-- historical APN > replaced below -->
            <!-- <network-id mcc="262" mnc="99"/><apn value="wrong"/> -->
            <apn value="internet"/></gsm>
            <!-- trailing comment -->"#,
    );
    assert_eq!(db.lookup("26207").unwrap().apn, "internet");
    assert!(db.lookup("26299").is_none());
}

#[test]
fn exact_plmn_width_and_leading_zeroes_do_not_select_another_operator() {
    let db = ProviderDb::from_xml(
        r#"
            <gsm><network-id mcc="310" mnc="26"/><apn value="two-digit"/></gsm>
            <gsm><network-id mcc="310" mnc="260"/><apn value="three-digit"/></gsm>
            <gsm><network-id mcc="310" mnc="026"/><apn value="leading-zero"/></gsm>"#,
    );
    assert_eq!(db.lookup("31026").unwrap().apn, "two-digit");
    assert_eq!(db.lookup("310260").unwrap().apn, "three-digit");
    assert_eq!(db.lookup("310026").unwrap().apn, "leading-zero");
    assert_eq!(db.lookup("310260123456789").unwrap().apn, "three-digit");
    assert_eq!(db.lookup("310269123456789").unwrap().apn, "two-digit");
    assert!(
        db.lookup("310269").is_none(),
        "exact unknown PLMN must not match prefix"
    );
}
