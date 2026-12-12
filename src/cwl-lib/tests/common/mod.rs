//! Safety checks shared by the Ministack tests of `cwl-lib` and `cwl-mount` (the latter includes this file with
//! `#[path]`). They make sure a test can never talk to real AWS. The unit tests at the bottom run offline.

/// A validated Ministack endpoint on this machine.
#[derive(Debug, Eq, PartialEq)]
pub struct LoopbackEndpoint {
    /// `localhost`, `127.0.0.1` or `[::1]`.
    pub host: String,
    /// The port of the URL; 80 if the URL has none.
    pub port: u16,
}

impl LoopbackEndpoint {
    /// `host:port`, usable with `TcpStream::connect` and as a `Host` header.
    pub fn authority(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Accept only `http://<host>[:<port>][/]` where the host is exactly `localhost`, `127.0.0.1` or `[::1]`.
/// Everything else is rejected: other schemes (Ministack is plain http, so https is refused too), user info
/// (`@`), paths, queries, fragments, whitespace and other hosts such as `localhost.evil.com`.
pub fn parse_loopback_endpoint(endpoint: &str) -> Result<LoopbackEndpoint, String> {
    let reject = |why: &str| Err(format!("refusing to run: endpoint {endpoint:?} {why}"));
    let Some(rest) = endpoint.strip_prefix("http://") else {
        return reject("must start with http://");
    };
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '@' | '/' | '\\' | '?' | '#' | '%'))
    {
        return reject("must be http://HOST[:PORT][/] without user info, path, query or fragment");
    }
    let (host, port) = if let Some(after) = authority.strip_prefix("[::1]") {
        ("[::1]", after)
    } else {
        match authority.find(':') {
            Some(i) => authority.split_at(i),
            None => (authority, ""),
        }
    };
    if !["localhost", "127.0.0.1", "[::1]"].contains(&host) {
        return reject("is not a loopback address (localhost, 127.0.0.1 or [::1])");
    }
    let port = match port {
        "" => 80,
        p => match p.strip_prefix(':') {
            Some(digits) if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) => {
                match digits.parse::<u16>() {
                    Ok(port) => port,
                    Err(_) => return reject("has a port out of range"),
                }
            }
            _ => return reject("has an invalid port"),
        },
    };
    Ok(LoopbackEndpoint {
        host: host.to_string(),
        port,
    })
}

/// Refuse to run if the AWS configuration of the user could be used: `AWS_PROFILE` must be unset or empty, and
/// `AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE` must be unset or `/dev/null`.
pub fn check_aws_config_env(get: impl Fn(&str) -> Option<String>) -> Result<(), String> {
    let hint = "run the tests with scripts/ministack-test.sh (mise run test-ministack), which sets them, or unset \
                AWS_PROFILE and set AWS_CONFIG_FILE=/dev/null and AWS_SHARED_CREDENTIALS_FILE=/dev/null";
    if let Some(profile) = get("AWS_PROFILE").filter(|p| !p.is_empty()) {
        return Err(format!("refusing to run: AWS_PROFILE={profile} is set; {hint}"));
    }
    for variable in ["AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE"] {
        if let Some(path) = get(variable).filter(|p| p != "/dev/null") {
            return Err(format!(
                "refusing to run: {variable}={path} is not /dev/null; {hint}"
            ));
        }
    }
    Ok(())
}

/// The validated endpoint from `CWL_MOUNT_MINISTACK_ENDPOINT`, after checking the AWS configuration environment.
/// Panics with an explanation if anything is unsafe.
pub fn checked_endpoint() -> (String, LoopbackEndpoint) {
    let endpoint = std::env::var("CWL_MOUNT_MINISTACK_ENDPOINT").unwrap_or_else(|_| {
        panic!("CWL_MOUNT_MINISTACK_ENDPOINT is not set; run these tests with scripts/ministack-test.sh")
    });
    let parsed = parse_loopback_endpoint(&endpoint).unwrap_or_else(|e| panic!("{e}"));
    if let Err(e) = check_aws_config_env(|name| std::env::var(name).ok()) {
        panic!("{e}");
    }
    (endpoint, parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_loopback_http_endpoints() {
        let ok = |s: &str| parse_loopback_endpoint(s).unwrap();
        assert_eq!(ok("http://localhost:4566").authority(), "localhost:4566");
        assert_eq!(ok("http://127.0.0.1:4567/").authority(), "127.0.0.1:4567");
        assert_eq!(ok("http://127.0.0.1").authority(), "127.0.0.1:80");
        assert_eq!(ok("http://[::1]:4566").authority(), "[::1]:4566");
        assert_eq!(ok("http://[::1]/").authority(), "[::1]:80");
    }

    #[test]
    fn rejects_everything_else() {
        for bad in [
            "",
            "localhost:4566",
            "https://localhost",
            "https://localhost:4566",
            "HTTP://localhost:4566",
            "http://localhost:x@evil",
            "http://localhost@evil.com",
            "http://user:pw@localhost:4566",
            "http://evil/localhost",
            "http://evil.com:4566/localhost",
            "http://localhost.evil.com",
            "http://localhost.evil.com:4566",
            "http://127.0.0.1.evil.com",
            "http://127.0.0.2:4566",
            "http://0.0.0.0:4566",
            "http://[::2]:4566",
            "http://[::1]x:4566",
            "http://localhost:",
            "http://localhost:45x6",
            "http://localhost:+80",
            "http://localhost:99999",
            "http://localhost:4566//",
            "http://localhost:4566/path",
            "http://localhost:4566/?a=b",
            "http://localhost:4566#frag",
            "http://localhost :4566",
            "http://localhost\\@evil.com",
            "http://",
            "http:///",
        ] {
            assert!(parse_loopback_endpoint(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| v.to_string())
    }

    #[test]
    fn aws_config_env_must_be_neutral() {
        assert!(check_aws_config_env(env(&[])).is_ok());
        assert!(check_aws_config_env(env(&[("AWS_PROFILE", "")])).is_ok());
        assert!(
            check_aws_config_env(env(&[
                ("AWS_CONFIG_FILE", "/dev/null"),
                ("AWS_SHARED_CREDENTIALS_FILE", "/dev/null")
            ]))
            .is_ok()
        );
        let err = check_aws_config_env(env(&[("AWS_PROFILE", "prod")])).unwrap_err();
        assert!(err.contains("scripts/ministack-test.sh"), "{err}");
        assert!(check_aws_config_env(env(&[("AWS_CONFIG_FILE", "/home/u/.aws/config")])).is_err());
        assert!(
            check_aws_config_env(env(&[(
                "AWS_SHARED_CREDENTIALS_FILE",
                "/home/u/.aws/credentials"
            )]))
            .is_err()
        );
    }
}
