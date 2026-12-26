use super::*;
use crate::config::Method;
use crate::swupdate::SourceKind;

/// `ota:status:<component>` carries the transfer accounting of the one install
/// model — and nothing from the deleted hop/chain plan.
#[test]
fn transfer_stats_publish_reuse_fetch_total_source_and_method() {
    let stats = TransferStats {
        reused: 300,
        fetched: 120,
        total: 420,
        source: SourceKind::Ble,
        method: Method::Delta,
    };
    let fields = stats.fields(Component::Mdb);
    let names: Vec<&str> = fields.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "reused:mdb",
            "fetched:mdb",
            "total:mdb",
            "source:mdb",
            "update-method:mdb"
        ]
    );
    let value = |name: &str| -> String {
        match fields.iter().find(|(k, _)| k == name).map(|(_, v)| v) {
            Some(Val::Text(t)) => t.clone(),
            other => panic!("{name}: {other:?}"),
        }
    };
    assert_eq!(value("reused:mdb"), "300");
    assert_eq!(value("fetched:mdb"), "120");
    assert_eq!(value("total:mdb"), "420");
    assert_eq!(value("source:mdb"), "ble");
    assert_eq!(value("update-method:mdb"), "delta");
}

#[test]
fn the_status_shape_has_no_chain_or_hop_accounting() {
    let stats = TransferStats {
        reused: 1,
        fetched: 2,
        total: 3,
        source: SourceKind::Cdn,
        method: Method::Full,
    };
    for component in [Component::Mdb, Component::Dbc] {
        for (name, value) in stats.fields(component) {
            let lower = name.to_ascii_lowercase();
            assert!(!lower.contains("hop"), "hop field survived: {name}");
            assert!(!lower.contains("chain"), "chain field survived: {name}");
            for excluded in ["delta-chain", "hops", "chain-length"] {
                assert!(
                    !lower.contains(excluded),
                    "excluded field {excluded}: {name}"
                );
            }
            if let Val::Text(text) = value {
                let text = text.to_ascii_lowercase();
                assert!(
                    !text.contains("chain"),
                    "{name} carries a chain value: {text}"
                );
            }
        }
    }
}

#[test]
fn a_terminal_transition_clears_the_transfer_accounting() {
    let reporter = Reporter::new(Component::Dbc);
    let cleared = reporter.cleared_fields();
    for field in [F_INSTALLED_VERSION, F_REUSED, F_FETCHED, F_TOTAL, F_SOURCE] {
        assert!(
            cleared
                .iter()
                .any(|(key, _)| key == &crate::bus::field(field, Component::Dbc)),
            "{field} is not cleared by a terminal transition"
        );
    }
}
