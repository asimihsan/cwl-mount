macro_rules! regex {
    ($re:literal $(,)?) => {{
        static RE: once_cell::sync::OnceCell<regex::Regex> = once_cell::sync::OnceCell::new();
        RE.get_or_init(|| regex::Regex::new($re).unwrap())
    }};
}

/// Check if the string is a valid AWS CloudWatch Logs log group name [1].
///
/// [1] https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_CreateLogGroup.html
pub fn valid_cwl_log_group_name<T: AsRef<str>>(log_group_name: T) -> bool {
    const MIN_LENGTH: usize = 1;
    const MAX_LENGTH: usize = 512;
    let log_group_name: &str = log_group_name.as_ref();
    if log_group_name.len() < MIN_LENGTH || log_group_name.len() > MAX_LENGTH {
        return false;
    }
    let pattern = regex!(
        r#"(?x)
    ^               # start of string
    [               # any of these characters
        [:alpha:]   # a-z and A-Z
        \d          # digit
        _
        /
        .
        \#          # pound sign
        -
    ]+
    $               # end of string
    "#
    );
    return pattern.is_match(log_group_name);
}

pub fn clap_validate_cwl_log_group_name<T: Into<String>>(log_group_name: T) -> Result<(), String> {
    let log_group_name = log_group_name.into();
    match valid_cwl_log_group_name(&log_group_name) {
        true => Ok(()),
        false => Err(format!(
            "{} is not a valid CloudWatch Logs log group name",
            log_group_name
        )),
    }
}

pub fn validate_regex(regex: String) -> Result<(), String> {
    match regex::Regex::new(&regex) {
        Ok(_) => Ok(()),
        Err(err) => Err(format!(
            "{} is not a valid regular expression for a log group filter: {}",
            regex, err
        )),
    }
}

#[derive(Clone)]
pub struct LogGroupNameMatcher {
    original_regex: String,
    matcher: regex::Regex,
}

// Manual impls: only `original_regex` takes part in Debug, equality and hashing;
// the compiled `matcher` is derived from it.
impl std::fmt::Debug for LogGroupNameMatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LogGroupNameMatcher")
            .field("original_regex", &self.original_regex)
            .finish()
    }
}

impl PartialEq for LogGroupNameMatcher {
    fn eq(&self, other: &Self) -> bool {
        self.original_regex == other.original_regex
    }
}

impl Eq for LogGroupNameMatcher {}

impl std::hash::Hash for LogGroupNameMatcher {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.original_regex.hash(state);
    }
}

impl LogGroupNameMatcher {
    pub fn new(re: &str) -> Self {
        let re = String::from(re);
        let matcher = regex::Regex::new(&re).unwrap();
        Self {
            original_regex: re,
            matcher,
        }
    }

    pub fn is_match(&self, expr: &str) -> bool {
        self.matcher.is_match(expr)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_valid_cwl_log_group_name_matches() {
        assert!(valid_cwl_log_group_name("Log-Group-03-/.#"));
    }

    #[test]
    fn test_clap_validate_cwl_log_group_name_matches() {
        assert!(clap_validate_cwl_log_group_name("Log-Group-03-/.#").is_ok());
    }

    #[test]
    fn test_valid_cwl_log_group_name_does_not_match_chars() {
        assert!(!valid_cwl_log_group_name("log-group+"));
    }

    #[test]
    fn test_clap_validate_cwl_log_group_name_does_not_match_chars() {
        assert!(clap_validate_cwl_log_group_name("log-group+").is_err());
    }

    #[test]
    fn test_valid_cwl_log_group_name_does_not_match_too_long() {
        let log_group_name: String = (0..1000).map(|_| "a").collect();
        assert!(!valid_cwl_log_group_name(log_group_name));
    }

    fn hash_of(m: &LogGroupNameMatcher) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        m.hash(&mut hasher);
        hasher.finish()
    }

    #[test]
    fn matchers_with_the_same_pattern_are_equal_and_hash_equal() {
        let a = LogGroupNameMatcher::new("^/aws/lambda/.*$");
        let b = LogGroupNameMatcher::new("^/aws/lambda/.*$");
        assert_eq!(a, b);
        assert_eq!(hash_of(&a), hash_of(&b));
        assert_eq!(a, a.clone());
        assert_eq!(hash_of(&a), hash_of(&a.clone()));
    }

    #[test]
    fn matchers_with_different_patterns_differ() {
        let a = LogGroupNameMatcher::new("a+");
        let b = LogGroupNameMatcher::new("a*");
        assert_ne!(a, b);
        assert_ne!(hash_of(&a), hash_of(&b));
    }

    #[test]
    fn matcher_debug_shows_only_the_original_regex() {
        let m = LogGroupNameMatcher::new("^/aws/(lambda|ecs)$");
        let debug = format!("{:?}", m);
        assert_eq!(
            debug,
            r#"LogGroupNameMatcher { original_regex: "^/aws/(lambda|ecs)$" }"#
        );
        assert!(!debug.contains("matcher:"));
    }

    #[test]
    fn matcher_matches_unanchored() {
        let m = LogGroupNameMatcher::new("lambda");
        assert!(m.is_match("/aws/lambda/fn"));
        assert!(!m.is_match("/aws/ecs/svc"));
    }
}
