use serde_json::Value;

// Used for both historical snapshots and live Google verification challenges.
pub fn google_validation_url(value: &str) -> Option<String> {
    let url = reqwest::Url::parse(value).ok()?;
    (url.scheme() == "https"
        && url.host_str() == Some("accounts.google.com")
        && url.username().is_empty()
        && url.password().is_none()
        && url.port_or_known_default() == Some(443))
        .then(|| url.to_string())
}

pub struct Verification {
    pub url: Option<String>,
}

fn requests_verification(message: &str) -> bool {
    message.contains("VALIDATION_REQUIRED")
        || message.to_ascii_lowercase().contains("verify your account to continue")
}

fn google_challenge(error: &Value) -> Option<Verification> {
    if error["code"] != 403 || error["status"] != "PERMISSION_DENIED" {
        return None;
    }
    let details = error["details"].as_array().map(Vec::as_slice).unwrap_or_default();
    let info = details.iter().find(|detail| detail["@type"] == "type.googleapis.com/google.rpc.ErrorInfo");
    if !info.is_some_and(|detail| detail["reason"] == "VALIDATION_REQUIRED")
        && !error["message"].as_str().is_some_and(requests_verification)
    {
        return None;
    }
    let url = info.and_then(|detail| detail["metadata"]["validation_url"].as_str())
        .and_then(google_validation_url)
        .or_else(|| {
            details.iter().filter(|detail| detail["@type"] == "type.googleapis.com/google.rpc.Help")
                .filter_map(|detail| detail["links"].as_array()).flatten()
                .filter(|link| link["description"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("Verify your account")))
                .find_map(|link| google_validation_url(link["url"].as_str()?))
        });
    Some(Verification { url })
}

pub fn verification_from_failure(messages: &[&str]) -> Option<Verification> {
    let mut required = false;
    for message in messages {
        required |= requests_verification(message);
        // CLI logs wrap the Google JSON response in a diagnostic prefix and more log lines.
        // Only take links from structured Google error details, never from arbitrary text.
        for (index, _) in message.match_indices('{') {
            if !message[index + 1..].trim_start().starts_with("\"error\"") {
                continue;
            }
            let mut values = serde_json::Deserializer::from_str(&message[index..]).into_iter::<Value>();
            if let Some(Ok(body)) = values.next() {
                if let Some(challenge) = google_challenge(&body["error"]) {
                    if challenge.url.is_some() { return Some(challenge); }
                    required = true;
                }
            }
        }
    }
    required.then_some(Verification { url: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_only_google_challenge_links_from_a_wrapped_cli_response() {
        let target = "https://accounts.google.com/signin/continue?first=1&second=2";
        let mut body = serde_json::json!({"error": {
            "code": 403, "status": "PERMISSION_DENIED", "message": "Verify your account to continue.",
            "details": [
                {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": "VALIDATION_REQUIRED",
                 "metadata": {"validation_url": target}},
                {"@type": "type.googleapis.com/google.rpc.Help",
                 "links": [{"description": "Verify your account", "url": "https://accounts.google.com/verify"}]}
            ]
        }});
        let log = format!("E1217 http_helpers.go:1104] Failed to make code assist backend request: {body:#}\nW1217 next line");
        let result = verification_from_failure(&["Verify your account to continue.", &log]).unwrap();
        assert_eq!(result.url.as_deref(), Some(target));
        body["error"]["details"][0]["metadata"]["validation_url"] = serde_json::json!("https://accounts.google.com.evil.invalid/");
        assert_eq!(verification_from_failure(&[&body.to_string()]).unwrap().url.as_deref(), Some("https://accounts.google.com/verify"));
        body["error"]["details"][1]["links"][0]["url"] = serde_json::json!("javascript:alert(1)");
        assert!(verification_from_failure(&[&body.to_string()]).unwrap().url.is_none());
        assert!(verification_from_failure(&["Verify your account to continue. https://accounts.google.com/foo"]).unwrap().url.is_none());
        assert!(verification_from_failure(&["PERMISSION_DENIED (code 403): The caller does not have permission"]).is_none());
        assert!(verification_from_failure(&["Please sign in"]).is_none());
    }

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
