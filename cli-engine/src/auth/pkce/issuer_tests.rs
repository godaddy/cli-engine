use super::issuer::IssuerCheck;

const ISSUER: &str = "https://oauth.example.com";

fn values(received: &[&str]) -> Vec<String> {
    received.iter().map(|value| (*value).to_owned()).collect()
}

fn problem(check: &IssuerCheck, received: &[&str]) -> String {
    check
        .verify(&values(received))
        .expect_err("the response should be rejected")
        .to_string()
}

#[test]
fn a_matching_issuer_is_accepted() {
    for check in [
        IssuerCheck::required(ISSUER),
        IssuerCheck::if_present(ISSUER),
    ] {
        check.verify(&values(&[ISSUER])).expect("matching issuer");
    }
}

#[test]
fn a_different_issuer_is_rejected_whether_or_not_it_is_required() {
    for check in [
        IssuerCheck::required(ISSUER),
        IssuerCheck::if_present(ISSUER),
    ] {
        assert!(problem(&check, &["https://evil.example.net"]).contains("different issuer"));
    }
}

#[test]
fn an_absent_issuer_is_rejected_only_when_required() {
    assert!(problem(&IssuerCheck::required(ISSUER), &[]).contains("no issuer"));
    IssuerCheck::if_present(ISSUER)
        .verify(&[])
        .expect("a server that never said it sends iss may omit it");
}

#[test]
fn an_empty_issuer_is_a_mismatch_not_an_absence() {
    assert!(problem(&IssuerCheck::if_present(ISSUER), &[""]).contains("different issuer"));
}

#[test]
fn a_repeated_issuer_is_rejected_even_when_every_value_matches() {
    for check in [
        IssuerCheck::required(ISSUER),
        IssuerCheck::if_present(ISSUER),
    ] {
        assert!(problem(&check, &[ISSUER, ISSUER]).contains("more than one"));
    }
}

/// Simple string comparison: no normalization of case, a trailing slash, or the
/// default port.
#[test]
fn the_comparison_is_exact() {
    let check = IssuerCheck::required(ISSUER);
    for near_miss in [
        "https://oauth.example.com/",
        "https://OAUTH.example.com",
        "https://oauth.example.com:443",
        "http://oauth.example.com",
        " https://oauth.example.com",
    ] {
        assert!(
            problem(&check, &[near_miss]).contains("different issuer"),
            "{near_miss}"
        );
    }
}

#[test]
fn the_message_never_echoes_the_received_value() {
    let hostile = "\u{1b}[2Jhttps://evil.example.net";
    let message = problem(&IssuerCheck::required(ISSUER), &[hostile]);

    assert!(!message.contains("evil.example.net"), "{message}");
    assert!(!message.contains('\u{1b}'), "{message:?}");
}
