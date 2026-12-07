use std::borrow::Cow;
use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::sync::LazyLock;

use url::Host;

#[derive(Default)]
struct Rules {
    exact: HashSet<Cow<'static, str>>,
    wildcard: HashSet<Cow<'static, str>>,
    exception: HashSet<Cow<'static, str>>,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let mut rules = Rules::default();
    for line in include_str!("public_suffix_list.dat").lines().map(str::trim) {
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        let (suffix, group) = if let Some(suffix) = line.strip_prefix("*.") {
            (suffix, &mut rules.wildcard)
        } else if let Some(suffix) = line.strip_prefix('!') {
            (suffix, &mut rules.exception)
        } else {
            (line, &mut rules.exact)
        };
        let suffix = if suffix.is_ascii() {
            Cow::Borrowed(suffix)
        } else {
            let Ok(Host::Domain(ascii)) = Host::parse(suffix) else {
                panic!("invalid domain in the bundled Public Suffix List: {suffix}");
            };
            Cow::Owned(ascii)
        };
        group.insert(suffix);
    }
    rules
});

/// Finds the registrable domain in a canonical lowercase ASCII URL host without a final root dot.
pub(super) fn registrable_domain(host: &str) -> Option<&str> {
    let mut suffix_start = host.rfind('.')? + 1;
    if !host.is_ascii() || host.contains(':') || host.parse::<Ipv4Addr>().is_ok() || host.split('.').any(str::is_empty)
    {
        return None;
    }

    // An unknown suffix uses the default "*" rule. Exceptions take priority over the longest
    // matching exact or wildcard rule, and the exception itself is the registrable domain.
    let mut previous_start = None;
    for start in std::iter::once(0).chain(host.match_indices('.').map(|(dot, _)| dot + 1)) {
        let suffix = &host[start..];
        if RULES.exception.contains(suffix) {
            return Some(suffix);
        }
        if RULES.exact.contains(suffix) {
            suffix_start = suffix_start.min(start);
        }
        if let Some(wildcard_start) = previous_start
            && RULES.wildcard.contains(suffix)
        {
            suffix_start = suffix_start.min(wildcard_start);
        }
        previous_start = Some(start);
    }

    let before_suffix = host[..suffix_start].strip_suffix('.')?;
    let registrable_start = before_suffix.rfind('.').map_or(0, |dot| dot + 1);
    Some(&host[registrable_start..])
}

#[cfg(test)]
mod tests {
    use super::registrable_domain;

    #[test]
    fn matches_public_private_and_unknown_suffixes() {
        assert_eq!(registrable_domain("a.b.example.com"), Some("example.com"));
        assert_eq!(registrable_domain("a.example.co.uk"), Some("example.co.uk"));
        assert_eq!(registrable_domain("a.project.github.io"), Some("project.github.io"));
        assert_eq!(registrable_domain("a.example.invalid"), Some("example.invalid"));
        assert_eq!(
            registrable_domain("a.example.xn--55qx5d.cn"),
            Some("example.xn--55qx5d.cn")
        );
    }

    #[test]
    fn applies_wildcard_and_exception_rules() {
        assert_eq!(registrable_domain("a.b.c.ck"), Some("b.c.ck"));
        assert_eq!(registrable_domain("a.www.ck"), Some("www.ck"));
        assert_eq!(registrable_domain("www.ck"), Some("www.ck"));
        assert_eq!(registrable_domain("c.ck"), None);
    }

    #[test]
    fn requires_a_label_above_the_suffix_and_rejects_ip_addresses() {
        assert_eq!(registrable_domain("com"), None);
        assert_eq!(registrable_domain("co.uk"), None);
        assert_eq!(registrable_domain("github.io"), None);
        assert_eq!(registrable_domain("localhost"), None);
        assert_eq!(registrable_domain("example..com"), None);
        assert_eq!(registrable_domain("127.0.0.1"), None);
        assert_eq!(registrable_domain("::ffff:127.0.0.1"), None);
        assert_eq!(registrable_domain("[::ffff:127.0.0.1]"), None);
    }
}
