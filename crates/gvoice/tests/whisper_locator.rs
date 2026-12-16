use gobby_voice::stt::artifact::admit_byte_locator;

#[test]
fn accepts_approved_https_locator_and_preserves_path_and_query() {
    let locator = admit_byte_locator(
        "https://us.aws.cdn.hf.co:443/artifact%20name?signature=synthetic%2Ftoken",
    )
    .expect("approved HTTPS locator");

    assert_eq!(locator.path(), "/artifact%20name");
    assert_eq!(locator.query(), Some("signature=synthetic%2Ftoken"));
}

#[test]
fn refuses_other_hosts() {
    for locator in [
        "https://huggingface.co/artifact",
        "https://sub.us.aws.cdn.hf.co/artifact",
        "https://us.aws.cdn.hf.co.example.test/artifact",
        "https://us.aws.cdn.hf.co./artifact",
    ] {
        assert!(admit_byte_locator(locator).is_none(), "{locator}");
    }
}

#[test]
fn refuses_other_schemes_and_ports() {
    for locator in [
        "http://us.aws.cdn.hf.co/artifact",
        "ftp://us.aws.cdn.hf.co/artifact",
        "https://us.aws.cdn.hf.co:8443/artifact",
    ] {
        assert!(admit_byte_locator(locator).is_none(), "{locator}");
    }
}

#[test]
fn refuses_malformed_relative_and_credentialed_locators() {
    for locator in [
        "",
        "/artifact",
        "//us.aws.cdn.hf.co/artifact",
        "https:us.aws.cdn.hf.co/artifact",
        "https://us.aws.cdn.hf.co:bad/artifact",
        "https://user@us.aws.cdn.hf.co/artifact",
        "https://user:pass@us.aws.cdn.hf.co/artifact",
        "https://@us.aws.cdn.hf.co/artifact",
    ] {
        assert!(admit_byte_locator(locator).is_none(), "refused locator");
    }
}
