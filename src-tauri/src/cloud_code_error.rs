// Verification links stored in historical account snapshots.
pub fn google_validation_url(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host_str() == Some("accounts.google.com")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443))
        .then(|| url.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verification_links_must_use_the_google_accounts_https_origin() {
        for url in ["javascript:alert(1)", "http://accounts.google.com/", "https://accounts.google.com.evil.invalid/",
            "https://accounts.google.com@evil.invalid/", "https://user@accounts.google.com/",
            "https://accounts.google.com:444/", "https://evil.invalid/?next=https://accounts.google.com/"] {
            assert!(google_validation_url(url).is_none(), "{url}");
        }
        assert!(google_validation_url("https://accounts.google.com:443/v3/signin/continue?fixture=1").is_some());
    }
}
