use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

use super::{
    Analysis, CampaignEvidence, ConfirmationMatches, Context, DestKind, Destination, MIN_BODY_GRAMS, Prepared, Reason,
    RegistrySnapshot, StoredFp, Tenure, authored_dense, authored_grams, destinations, fingerprint, lexicon,
    normalization, quotes, url_host_key,
};

const WARNING_DISTANCE: usize = 12;
const LONGEST_WARNING_MARKER: usize = 3;
const MIN_REPORT_DENSE_CHARS: usize = 6;
const MIN_QUOTED_DENSE_CHARS: usize = 8;
const MIN_FINGERPRINT_CONTAINMENT: f32 = 0.8;
const MAX_OUTSIDE_BODY_GRAMS: usize = 16;
static WARNING_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"小心|注意|[当當]心|[诈詐][骗騙]|[骗騙]子|[别別][买買]|不要[买買]|[广廣]告|[检檢][举舉]|[举舉][报報]|又[来來]了|是[骗騙]")
        .unwrap()
});
static WARNING_QUESTION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[这這]是([^\n。！？!?；;]+?)[吗嗎]").unwrap());
static REPORT_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"骗|小心|注意|当心|别点|不要买|广告|检举|举报|假的|钓鱼|(?-u:\b(?:scam|phishing)\b)").unwrap()
});

pub(crate) fn body_edit_text_allowed(current: &Prepared, fp: &StoredFp) -> bool {
    let dense = authored_dense(current);
    let grams = fingerprint::ordered_grams(&dense);
    let outside_grams = grams
        .iter()
        .filter(|gram| fp.grams.binary_search(gram).is_err())
        .collect::<HashSet<_>>();
    if outside_grams.len() > MAX_OUTSIDE_BODY_GRAMS {
        return false;
    }

    let has_marker = |segment: &str| {
        WARNING_MARKER.is_match(segment)
            || REPORT_MARKER.is_match(segment)
            // Normalization already case-folded the text, and the dense form has no word boundaries.
            || segment.contains("scam")
            || segment.contains("phishing")
    };
    let mut inside_until = 0;
    let mut outside_start = None;
    for (index, (byte, _)) in dense.char_indices().enumerate() {
        if grams.get(index).is_some_and(|gram| !outside_grams.contains(gram)) {
            inside_until = index + 3;
        }
        if index >= inside_until {
            outside_start.get_or_insert(byte);
        } else if outside_start
            .take()
            .is_some_and(|start| has_marker(&dense[start..byte]))
        {
            return false;
        }
    }
    !outside_start.is_some_and(|start| has_marker(&dense[start..]))
}

pub(crate) fn analyze(
    current: &Prepared,
    previous: Option<&Prepared>,
    registry: &RegistrySnapshot,
    ctx: &Context,
    confirmations: &mut ConfirmationMatches,
) -> Analysis {
    let (lexicon, categories) = lexicon_score(current);
    let mut result = Analysis {
        lexicon,
        categories,
        score: 0.0,
        reasons: Vec::new(),
        campaign: CampaignEvidence::None,
        warning_context: false,
        fp_hits: Vec::new(),
        fp_content: false,
        fp_confirmed_body: None,
        dest_hits: Vec::new(),
    };
    let promoted: Vec<_> = promoted_destinations(current, registry).collect();
    let has_solicitation = lexicon >= 4.0;
    if has_solicitation {
        result.add(
            "lexicon",
            if lexicon >= 6.0 { 3.0 } else { 2.0 },
            result.categories.join(", "),
        );
    }
    if let Some(destination) = promoted.first() {
        result.add(
            "destination",
            1.0,
            destination_evidence(destination, &destination.value),
        );
    }
    if current.carrier.as_deref() == Some("contact") {
        result.add("contact_card", 2.0, "分享聯絡方式");
    }
    if has_solicitation {
        if let Some(destination) = promoted.iter().find(|d| d.is_bot || d.kind == DestKind::Tme) {
            result.add("dest_bot", 1.0, destination.value.clone());
        }
        if let Some(destination) = promoted.iter().find(|d| d.framed) {
            result.add("frame", 1.0, destination.value.clone());
        }
    }

    let (matched_destinations, quoted_campaign) =
        score_campaign(&mut result, current, &promoted, registry, confirmations);
    if ctx.edit_age_secs.is_some_and(|age| (0..=600).contains(&age))
        && let Some(previous) = previous
    {
        if let Some(dest) = promoted.iter().find(|current| {
            current.kind != DestKind::Contact
                && !previous
                    .destinations
                    .iter()
                    .any(|old| old.kind == current.kind && old.value == current.value)
        }) {
            result.add("edit_introduced", 2.0, destination_evidence(dest, &dest.value));
        } else if has_solicitation && lexicon_score(previous).0 < 4.0 {
            result.add("edit_introduced", 2.0, "Lexicon reached 4 points");
        }
    }
    match ctx.tenure {
        Tenure::New => result.add("tenure_new", 1.0, "New sender"),
        Tenure::Veteran => result.add("tenure_veteran", -2.0, "Veteran or approved sender"),
        Tenure::Recent | Tenure::Established | Tenure::Unknown => {}
    }
    if ctx.account_scan_hit {
        result.add("account_scan", 2.0, "Confirmed destination in sender profile");
    }
    if quoted_campaign {
        result.add(
            "quoted_campaign",
            (4.0 - result.score).max(0.0),
            "Campaign evidence is quoted in a substantive warning",
        );
        result.warning_context = true;
    }
    if result.score > 6.9
        && (quoted_campaign
            || (result.fp_hits.is_empty() && warning_context(current, &result.categories, &matched_destinations)))
    {
        result.warning_context = true;
        let evidence = if quoted_campaign {
            "Quoted campaign report"
        } else {
            "Authored warning without a call to action"
        };
        result.add("warning_cap", 6.9 - result.score, evidence);
        result.score = 6.9;
    }
    // A single sell category or a rate card can fall below the lexicon threshold.
    // Fill only the gap to review, preserving campaign, edit and automatic-action tiers.
    if result.score < 4.0
        && matches!(ctx.tenure, Tenure::New | Tenure::Recent)
        && promoted.iter().any(|dest| dest.kind == DestKind::Handle)
        && let Some(handle) = cloud_offer_handle(current, registry)
    {
        result.add("cloud_offer", 4.0 - result.score, handle);
    }
    result
}

pub(crate) fn excluded_offer(current: &Prepared) -> bool {
    static REPORT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"警告|警惕|警示|提醒|提防|慎防|请勿|勿联系|勿联络|不要联系|不要联络|投诉|报案|冒充|假冒",
            r"|引用|转贴|转载|转发|原文|有人贴|有人发|(?m:^\s*>)",
        ))
        .unwrap()
    });
    current.carrier.is_some()
        || REPORT_MARKER.is_match(&current.norm)
        || WARNING_MARKER.is_match(&current.norm)
        || REPORT.is_match(&current.norm)
        || !quotes::spans(&current.norm).is_empty()
}

/// Local evidence for the opt-in decision only. A generic sale never changes
/// the normal score, and a judge verdict is still required by the caller.
pub(crate) fn explicit_offer(prepared: &Prepared, registry: &RegistrySnapshot) -> bool {
    static CONTACT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"欢迎咨询|欢迎洽询|欢迎订购|欢迎下单|业务联系|业务咨询|有意请联系|有意私聊|请联系|请联络",
            r"|请洽|请私聊|请私信|请私讯|私信我|私聊我|购买请找|下单请找|下单|订购|购买链接|购买地址|客服",
        ))
        .unwrap()
    });
    static SHOP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"/(?:buy|shop|store|order|checkout|products?|cart)(?:/|[?#]|\z)").unwrap());
    // Preparation deduplicates by (kind, canonical key), so a mention and a
    // t.me link to the same bot still identify one unambiguous destination.
    let [dest] = prepared.destinations.as_slice() else {
        return false;
    };
    if registry.exempts(dest) || excluded_offer(prepared) {
        return false;
    }
    let text = &prepared.original;
    let visible = destinations::visible_occurrences(text, &prepared.destinations);
    if visible.is_empty() {
        return false;
    }
    let prose = super::strip_ranges(text, visible.iter().map(|(span, _)| span.clone()).collect());
    let prose = normalization::normalize(&prose);
    if !lexicon::seller_context(&prose) {
        return false;
    }
    if cloud_route(prepared, registry, &prose, &visible).is_some() {
        return true;
    }
    if !lexicon::direct_sale(&prose) {
        return false;
    }
    match dest.kind {
        DestKind::Handle if dest.is_bot => return true,
        DestKind::Handle => {}
        DestKind::Tme
            if dest
                .value
                .trim_start_matches("t.me/+")
                .contains(|c: char| c.is_ascii_alphabetic()) => {}
        DestKind::Url => {
            return !dest.value.contains("://")
                && url_host_key(dest).is_some_and(|host| !registry.allowlist.contains(&host))
                && SHOP.is_match(&dest.value);
        }
        _ => return false,
    }
    visible.iter().any(|(span, _)| {
        let (before, after) = contact_context(text, span);
        CONTACT.find_iter(&before).any(|hit| hit.end() == before.len())
            || CONTACT.find(&after).is_some_and(|hit| hit.start() == 0)
    })
}

fn contact_context(text: &str, span: &Range<usize>) -> (String, String) {
    const CONTACT_WINDOW: usize = 24;
    let start = text[..span.start]
        .char_indices()
        .rev()
        .nth(CONTACT_WINDOW - 1)
        .map_or(0, |(i, _)| i);
    let end = text[span.end..]
        .char_indices()
        .nth(CONTACT_WINDOW)
        .map_or(text.len(), |(i, _)| span.end + i);
    let before = normalization::lexview(&normalization::normalize(&text[start..span.start]));
    let after = normalization::lexview(&normalization::normalize(&text[span.end..end]));
    (before, after)
}

fn cloud_offer_handle(current: &Prepared, registry: &RegistrySnapshot) -> Option<String> {
    if excluded_offer(current) {
        return None;
    }
    let visible = destinations::visible_occurrences(&current.original, &current.destinations);
    let prose = super::strip_ranges(
        &current.original,
        visible.iter().map(|(span, _)| span.clone()).collect(),
    );
    cloud_route(current, registry, &normalization::normalize(&prose), &visible)
}

fn cloud_route(
    current: &Prepared,
    registry: &RegistrySnapshot,
    prose: &str,
    visible: &[(Range<usize>, Destination)],
) -> Option<String> {
    static RATE_REDIRECT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:商务|业务)(?:请)?(?:联系|洽谈|咨询|合作|对接|接洽|私聊|找)",
            r"|(?:下单|购买|订购|合作|详情)(?:请)?(?:联系|私聊|找|洽)",
            r"|(?:点击|点开|查看|访问|打开|移步|进入|戳|点|看|见|进)(?:我|我的|个人)?(?:主页|头像|简介|个人资料|个人页)",
        ))
        .unwrap()
    });
    const CONTACT: &[&str] = &[
        "业务咨询",
        "业务洽询",
        "业务联系",
        "业务详情",
        "业务详询",
        "业务请洽",
        "业务请联系",
        "详细业务",
        "详情请洽",
        "详情请联系",
        "详情咨询",
        "详情联系",
        "详询",
    ];
    let text = &current.original;
    let rate_card = lexicon::cloud_price_list(prose);
    if !rate_card && !lexicon::cloud_key_offer(prose) {
        return None;
    }
    for (span, dest) in visible {
        if dest.kind != DestKind::Handle || registry.exempts(dest) || !text[span.clone()].starts_with('@') {
            continue;
        }
        // Check the invitation next to this exact mention, even with arrows or invisible marks.
        let (before, after) = contact_context(text, span);
        let linked_rate = rate_card
            && (RATE_REDIRECT.find_iter(&before).any(|hit| hit.end() == before.len())
                || RATE_REDIRECT.find(&after).is_some_and(|hit| hit.start() == 0)
                || (dest.framed
                    && current.destinations.len() == 1
                    && RATE_REDIRECT.is_match(&normalization::lexview(prose))));
        if linked_rate
            || CONTACT
                .iter()
                .any(|term| before.ends_with(term) || after.starts_with(term))
        {
            return Some(dest.value.clone());
        }
    }
    None
}

fn lexicon_score(prepared: &Prepared) -> (f32, Vec<String>) {
    if prepared.norm.is_empty() {
        return (0.0, Vec::new());
    }
    lexicon::score(&prepared.norm, &prepared.original)
}

fn promoted_destinations<'a>(
    prepared: &'a Prepared,
    registry: &'a RegistrySnapshot,
) -> impl Iterator<Item = &'a Destination> {
    prepared
        .destinations
        .iter()
        .filter(|destination| destination.kind != DestKind::Contact || prepared.carrier.as_deref() == Some("contact"))
        .filter(|destination| !registry.exempts(destination))
}

fn destination_evidence(destination: &Destination, value: &str) -> String {
    if destination.kind == DestKind::Contact {
        "分享聯絡方式".into()
    } else {
        value.to_owned()
    }
}

fn score_campaign<'a>(
    result: &mut Analysis,
    current: &Prepared,
    promoted: &[&'a Destination],
    registry: &RegistrySnapshot,
    confirmations: &mut ConfirmationMatches,
) -> (Vec<&'a Destination>, bool) {
    let mut confirmed = None;
    let mut provisional = None;
    let mut campaign = None;
    let mut matched = Vec::new();
    let mut account_hits = Vec::new();
    for &destination in promoted {
        let key = &destination.value;
        let host_key = url_host_key(destination);
        if let Some(hit) = matching_key(&registry.confirmed_destinations, key, host_key.as_deref()) {
            confirmed.get_or_insert_with(|| ("confirmed_dest", destination_evidence(destination, hit)));
            // Both keys can support the match, even when the scoring reason displays only one.
            for matched in std::iter::once(key.as_str()).chain(host_key.as_deref()) {
                if let Some(sources) = registry.shared.destinations.get(matched) {
                    confirmations.shared.extend(sources);
                } else if registry.confirmed_destinations.contains(matched) {
                    confirmations.local_confirmed = true;
                }
            }
        } else if let Some(hit) = matching_key(&registry.provisional_destinations, key, host_key.as_deref()) {
            provisional.get_or_insert_with(|| ("provisional_dest", destination_evidence(destination, hit)));
        } else {
            if destination.kind != DestKind::Contact
                && result.lexicon >= 4.0
                && let Some(&accounts) = registry.campaign_accounts.get(key)
                && accounts >= 2
            {
                campaign.get_or_insert_with(|| ("campaign", format!("{key}: {accounts} accounts in 24 h")));
                account_hits.push(destination);
            }
            continue;
        }
        result.dest_hits.push(key.clone());
        matched.push(destination);
    }

    let mut matched_fingerprints = Vec::new();
    if current.allows_fingerprints()
        && !registry.fingerprints.is_empty()
        && fingerprint::eligible(fingerprint::dense_len(&current.norm), &current.grams)
    {
        for fp in &registry.fingerprints {
            if !fingerprint::eligible(fp.dense_len, &fp.grams) {
                continue;
            }
            let overlap = fingerprint::containment(&current.grams, &fp.grams);
            if overlap >= MIN_FINGERPRINT_CONTAINMENT {
                result.fp_hits.push(fp.id);
                matched_fingerprints.push(fp);
                let (best, code) = if fp.confirmed {
                    if let Some(hit) = registry.shared.fingerprints.get(&fp.id) {
                        confirmations.shared.push(*hit);
                    } else {
                        confirmations.local_confirmed = true;
                    }
                    (&mut confirmed, "fp_confirmed")
                } else {
                    (&mut provisional, "fp_provisional")
                };
                best.get_or_insert_with(|| (code, format!("Fingerprint {} ({overlap:.2} containment)", fp.id)));
            }
        }
    }

    let body_candidates = current.carrier.is_none() && !registry.confirmed_body_fingerprints.is_empty();
    if !matched_fingerprints.is_empty() || body_candidates {
        let grams = authored_grams(current);
        let matches = |fp: &StoredFp| fingerprint::containment(&grams, &fp.grams) >= MIN_FINGERPRINT_CONTAINMENT;
        result.fp_content = matched_fingerprints.iter().any(|fp| matches(fp));
        if body_candidates {
            result.fp_confirmed_body = registry
                .confirmed_body_fingerprints
                .iter()
                .find(|fp| fp.confirmed && fp.grams.len() >= MIN_BODY_GRAMS && matches(fp))
                .map(|fp| fp.id);
        }
    }
    if is_quoted_report(current, &matched, &account_hits, &matched_fingerprints) {
        return (matched, true);
    }
    if let Some((code, evidence)) = provisional.or(campaign) {
        result.campaign = CampaignEvidence::Provisional;
        result.add(code, 3.0, evidence);
    }
    if let Some((code, evidence)) = confirmed {
        result.campaign = CampaignEvidence::Confirmed;
        result.add(code, 5.0, evidence);
    }
    (matched, false)
}

fn matching_key<'a>(registry: &HashSet<String>, exact: &'a str, host: Option<&'a str>) -> Option<&'a str> {
    registry
        .contains(exact)
        .then_some(exact)
        .or_else(|| host.filter(|key| registry.contains(*key)))
}

fn is_quoted_report(
    current: &Prepared,
    registry_hits: &[&Destination],
    account_hits: &[&Destination],
    fingerprints: &[&StoredFp],
) -> bool {
    if registry_hits.is_empty() && account_hits.is_empty() && fingerprints.is_empty() {
        return false;
    }
    let text = &current.original;
    let spans = quotes::spans(text);
    if spans.is_empty() || spans.iter().any(|span| destinations::pointer_adjacent(text, span)) {
        return false;
    }
    let outside = outside_ranges(text.len(), &spans);
    if !has_substantive_warning(text, &outside) || authored_has_pitch(text, &outside) {
        return false;
    }

    let visible = destinations::visible_occurrences(text, &current.destinations);
    if visible.iter().any(|(occurrence, _)| {
        enclosing_quote(&spans, occurrence).is_some_and(|index| frame_touches_quote(text, &spans[index], occurrence))
    }) {
        return false;
    }
    let mut occupied: Vec<_> = visible.iter().map(|(occurrence, _)| occurrence).collect();
    occupied.sort_unstable_by_key(|range| range.start);
    let substantive: Vec<_> = spans
        .iter()
        .map(|span| quote_has_enough_text(text, span, &occupied))
        .collect();
    let mut participating = vec![false; spans.len()];
    if !registry_hits.is_empty() || !account_hits.is_empty() {
        let mut hits: HashMap<_, _> = registry_hits
            .iter()
            .chain(account_hits)
            .map(|dest| ((dest.kind, dest.value.as_str()), false))
            .collect();
        for (occurrence, dest) in &visible {
            if let Some(seen) = hits.get_mut(&(dest.kind, dest.value.as_str())) {
                let Some(index) = enclosing_quote(&spans, occurrence).filter(|&index| substantive[index]) else {
                    return false;
                };
                participating[index] = true;
                *seen = true;
            }
        }
        if hits.values().any(|seen| !seen) {
            return false;
        }
    }

    if !fingerprints.is_empty()
        && !fingerprints_are_quoted(
            current,
            fingerprints,
            &spans,
            &outside,
            &substantive,
            &mut participating,
        )
    {
        return false;
    }
    let mut matched_spans = participating
        .iter()
        .enumerate()
        .filter_map(|(index, &used)| used.then_some(index));
    let Some(first) = matched_spans.next().filter(|&index| substantive[index]) else {
        return false;
    };
    let Some(second) = matched_spans.next() else {
        return true;
    };
    matched_spans.next().is_none()
        && substantive[second]
        && outside[first + 1..=second]
            .iter()
            .all(|span| normalization::dense(&normalization::normalize(&text[span.clone()])).is_empty())
}

fn fingerprints_are_quoted(
    current: &Prepared,
    fingerprints: &[&StoredFp],
    quotes: &[Range<usize>],
    outside: &[Range<usize>],
    substantive: &[bool],
    participating: &mut [bool],
) -> bool {
    // Count actual matching hashes once, even when stored variants share them.
    let matched_grams: HashSet<_> = fingerprints
        .iter()
        .flat_map(|fp| fp.grams.iter().copied())
        .filter(|gram| current.grams.binary_search(gram).is_ok())
        .collect();

    let source = fingerprint::OriginalLines::new(current);
    let mut dense = String::new();
    let mut origin = Vec::new();
    let mut append = |range: &Range<usize>, quote| {
        let part = source.dense(range.clone());
        origin.extend(std::iter::repeat_n(quote, part.chars().count()));
        dense.push_str(&part);
    };
    for (index, (authored, quote)) in outside.iter().zip(quotes).enumerate() {
        append(authored, None);
        append(quote, Some(index));
    }
    append(outside.last().unwrap(), None);

    let mut quoted_grams = Vec::new();
    let mut authored_grams = Vec::new();
    let mut outside_matches = HashSet::new();
    for (gram, locations) in fingerprint::ordered_grams(&dense).into_iter().zip(origin.windows(3)) {
        let matched = matched_grams.contains(&gram);
        if matched {
            for &index in locations.iter().flatten() {
                if !substantive[index] {
                    return false;
                }
                participating[index] = true;
            }
        }
        match locations {
            [Some(a), Some(b), Some(c)] if a == b && b == c && substantive[*a] => quoted_grams.push(gram),
            [None, None, None] => {
                authored_grams.push(gram);
                if matched {
                    outside_matches.insert(gram);
                }
            }
            _ if matched => {
                // A crossing hash counts outside even if it repeats inside a quote.
                outside_matches.insert(gram);
            }
            _ => {}
        }
    }

    quoted_grams.sort_unstable();
    quoted_grams.dedup();
    let quoted_len = origin.iter().flatten().filter(|&&index| substantive[index]).count();
    if !fingerprint::eligible(quoted_len, &quoted_grams) {
        return false;
    }
    authored_grams.sort_unstable();
    authored_grams.dedup();
    let authored_len = origin.iter().filter(|location| location.is_none()).count();
    if (fingerprint::eligible(authored_len, &authored_grams)
        && fingerprints
            .iter()
            .any(|fp| fingerprint::containment(&authored_grams, &fp.grams) >= MIN_FINGERPRINT_CONTAINMENT))
        || authored_grams
            .iter()
            .any(|gram| matched_grams.contains(gram) && quoted_grams.binary_search(gram).is_err())
    {
        return false;
    }
    let quoted_matches = matched_grams
        .iter()
        .filter(|gram| !outside_matches.contains(gram) && quoted_grams.binary_search(gram).is_ok())
        .count();
    quoted_matches > 0 && quoted_matches as f32 / matched_grams.len() as f32 >= MIN_FINGERPRINT_CONTAINMENT
}

fn outside_ranges(text_len: usize, quotes: &[Range<usize>]) -> Vec<Range<usize>> {
    let mut ranges = Vec::with_capacity(quotes.len() + 1);
    let mut offset = 0;
    for quote in quotes {
        ranges.push(offset..quote.start);
        offset = quote.end;
    }
    ranges.push(offset..text_len);
    ranges
}

fn authored_has_pitch(text: &str, outside: &[Range<usize>]) -> bool {
    // The underscore survives lexview, keeping terms from joining across a removed quote.
    let authored = outside
        .iter()
        .map(|span| &text[span.clone()])
        .collect::<Vec<_>>()
        .join(" _ ");
    lexicon::score(&normalization::normalize(&authored), &authored).0 >= 4.0
}

fn enclosing_quote(quotes: &[Range<usize>], occurrence: &Range<usize>) -> Option<usize> {
    let index = quotes.partition_point(|span| span.end <= occurrence.start);
    quotes
        .get(index)
        .filter(|span| span.start <= occurrence.start && span.end >= occurrence.end)
        .map(|_| index)
}

fn frame_touches_quote(text: &str, quote: &Range<usize>, occurrence: &Range<usize>) -> bool {
    destinations::pointer_adjacent(text, quote)
        || destinations::pointer_adjacent(text, &(quote.start..occurrence.end))
        || destinations::pointer_adjacent(text, &(occurrence.start..quote.end))
}

fn quote_has_enough_text(text: &str, quote: &Range<usize>, occupied: &[&Range<usize>]) -> bool {
    let count = |part: &str| normalization::dense(&normalization::normalize(part)).chars().count();
    let mut dense_chars = 0;
    let mut offset = quote.start;
    let first = occupied.partition_point(|span| span.start < quote.start);
    for range in occupied[first..].iter().take_while(|span| span.start < quote.end) {
        if range.start > offset {
            dense_chars += count(&text[offset..range.start]);
        }
        offset = offset.max(range.end.min(quote.end));
    }
    dense_chars + count(&text[offset..quote.end]) >= MIN_QUOTED_DENSE_CHARS
}

fn has_substantive_warning(text: &str, outside: &[Range<usize>]) -> bool {
    let mut dense_chars = 0;
    let mut has_warning = false;
    for span in outside {
        let part = normalization::normalize(&text[span.clone()]);
        dense_chars += normalization::dense(&part).chars().count();
        has_warning |= REPORT_MARKER.is_match(&part);
        if dense_chars >= MIN_REPORT_DENSE_CHARS && has_warning {
            return true;
        }
    }
    false
}

fn warning_context(current: &Prepared, categories: &[String], matched_destinations: &[&Destination]) -> bool {
    let text = &current.original;
    if matched_destinations.is_empty()
        || text.lines().filter(|line| !line.trim().is_empty()).take(4).count() > 3
        || categories.iter().any(|category| category == "cta")
    {
        return false;
    }
    let view = normalization::lexview(&current.norm);
    if ["私聊我", "私讯我", "找我", "联系我"]
        .iter()
        .any(|phrase| view.contains(phrase))
    {
        return false;
    }
    let warned_lines: Vec<_> = text
        .split_inclusive('\n')
        .scan(0, |start, line| {
            let span = *start..*start + line.len();
            *start = span.end;
            Some((span, line))
        })
        .filter_map(|(span, line)| WARNING_MARKER.is_match(line).then_some(span))
        .collect();
    let questions: Vec<_> = WARNING_QUESTION
        .captures_iter(text)
        .map(|question| question.get(1).unwrap().range())
        .collect();
    if warned_lines.is_empty() && questions.is_empty() {
        return false;
    }

    let visible = destinations::visible_occurrences(text, &current.destinations);
    let quote_spans = quotes::spans(text);
    let authored_pitch = !quote_spans.is_empty() && authored_has_pitch(text, &outside_ranges(text.len(), &quote_spans));
    let mut hits: HashMap<_, _> = matched_destinations
        .iter()
        .map(|dest| ((dest.kind, dest.value.as_str()), (dest.framed, false)))
        .collect();
    let mut nearby = false;
    for (span, dest) in &visible {
        let Some((framed, visible)) = hits.get_mut(&(dest.kind, dest.value.as_str())) else {
            continue;
        };
        *visible = true;
        let quote_blocks_warning = enclosing_quote(&quote_spans, span)
            .is_some_and(|index| authored_pitch || frame_touches_quote(text, &quote_spans[index], span));
        if !*framed && !nearby && !quote_blocks_warning {
            let question_index = questions.partition_point(|question| question.start <= span.start);
            nearby = warned_lines.iter().any(|line| line.contains(&span.start))
                || warning_immediately_before(&text[..span.start])
                || (question_index > 0 && questions[question_index - 1].end >= span.end);
        }
    }
    nearby && hits.values().all(|&(_, visible)| visible)
}

fn warning_immediately_before(prefix: &str) -> bool {
    let window_start = prefix
        .char_indices()
        .rev()
        .nth(WARNING_DISTANCE + LONGEST_WARNING_MARKER - 1)
        .map_or(0, |(offset, _)| offset);
    let window = &prefix[window_start..];
    WARNING_MARKER
        .find_iter(window)
        .any(|marker| window[marker.end()..].chars().count() <= WARNING_DISTANCE)
}

impl Analysis {
    /// Record an authored profile invitation for review after the enforcement decision.
    pub(crate) fn add_profile_pointer(&mut self) {
        self.add("profile_pointer", 0.0, "引導查看個人檔案");
    }

    fn add(&mut self, code: &str, points: f32, evidence: impl Into<String>) {
        self.score += points;
        self.reasons.push(Reason {
            code: code.into(),
            points,
            evidence: evidence.into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::explicit_offer;
    use crate::model::Authored;
    use crate::spam::{Context, Prepared, RegistrySnapshot, Tenure, analyze, prepare};

    fn message(text: &str) -> Prepared {
        prepare(&Authored {
            text: text.into(),
            ..Authored::default()
        })
    }

    #[test]
    fn cloud_offer_checks_the_pitch_even_above_the_review_floor() {
        let registry = RegistrySnapshot::default();
        let current = message("現貨供應 星海雲 key，提供售後，業務詳情 @example_seller🎁");
        let ctx = Context {
            tenure: Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        };
        let analysis = analyze(&current, None, &registry, &ctx);
        assert_eq!(analysis.score, 5.0);
        assert!(!analysis.reasons.iter().any(|reason| reason.code == "cloud_offer"));
        assert!(explicit_offer(&current, &registry));
        assert!(explicit_offer(
            &message("现货供应 NebulaCloud k\u{e01ab}ey @fixture_dealer ← 业务详情"),
            &registry
        ));
    }

    #[test]
    fn cloud_offer_rate_card_reaches_review_without_sell_or_key() {
        let registry = RegistrySnapshot::default();
        for text in [
            "📋 雲端 A\u{fe0b}PI 額度報價\n北星模型：＄0.37／標準美元⭐\n海霧推理：0.28 人民幣／單位\n商務聯繫 ➡️ @example_seller ⬅️",
            "A\u{1d165}PI 额度价格\n飞鸢 .20／标准美元\n晴空 0.3\u{1d165}9 USD/单位\n📌 @fixture_dealer ← 查看个人主页",
            "模型服务价目表\n星河：¥1.30\n晨曦：HKD 2.40\n点击头像查看详细方案\n👉 @fixture_dealer 👈",
            "額度報價\n北辰雲：0.31 元／標準美元\n南星雲：0.22 美金／單位\n下單請找 @fixture_dealer",
        ] {
            let current = message(text);
            assert!(explicit_offer(&current, &registry), "{text}");
            for tenure in [Tenure::New, Tenure::Recent] {
                let ctx = Context {
                    tenure,
                    edit_age_secs: None,
                    account_scan_hit: false,
                };
                let analysis = analyze(&current, None, &registry, &ctx);
                assert!(!analysis.categories.iter().any(|category| category == "sell"));
                assert_eq!(analysis.score, 4.0, "{text}");
                assert!(analysis.reasons.iter().any(|reason| reason.code == "cloud_offer"));
            }
        }
    }

    #[test]
    fn cloud_offer_rate_card_requires_distinct_priced_lines_and_a_sales_route() {
        let registry = RegistrySnapshot {
            member_handles: ["alice".into()].into(),
            allowlist: ["fixture_helper".into()].into(),
            ..RegistrySnapshot::default()
        };
        let prices = "雲端 API 額度報價\n北星：$0.37\n海霧：0.28 美元";
        let route = "商務聯繫 @example_seller";
        for text in [
            format!("{prices}\n@example_seller"),
            format!("{prices}\n👉 @example_seller 👈"),
            format!("{prices}\n商務聯繫 @alice，抄送 @example_seller"),
            format!("{prices}\n查看個人主頁 @fixture_helper"),
            format!("{prices}\n商務聯繫"),
            format!("「{prices}\n{route}」"),
            format!("檢舉\n{prices}\n{route}"),
            format!("请问哪个划算？\n{prices}\n{route}"),
            format!("費用比較\n{prices}\n{route}"),
            format!("報價文件\n{prices}\n{route}"),
            format!("自用清單\n{prices}\n{route}"),
            format!("北星 $0.37\n海霧 $0.28\n{route}"),
            format!("報價\n水果 $0.37\n蔬菜 $0.28\n{route}"),
            format!("雲端 API\n北星 $0.37 海霧 $0.28\n{route}"),
            format!("雲端 API\n北星 $0.37\n北星 $0.37\n{route}"),
            format!("雲端 API\n北星 0.37\n海霧 0.28\n{route}"),
            format!("雲端 API\n北星 $0\n海霧 $0.28\n{route}"),
        ] {
            assert!(!explicit_offer(&message(&text), &registry), "{text}");
        }
    }

    #[test]
    fn cloud_offer_excludes_reports_buyers_and_exempt_destinations_at_any_score() {
        let registry = RegistrySnapshot {
            allowlist: ["fixture_helper".into()].into(),
            member_handles: ["alice".into()].into(),
            ..RegistrySnapshot::default()
        };
        let pitch = "現貨供應 星海雲 key，提供售後，業務詳情 @example_seller";
        for prefix in [
            "警告",
            "警惕",
            "檢舉",
            "举报",
            "請勿聯絡",
            "小心诈骗",
            "求購",
            "询价",
            "> ",
        ] {
            assert!(
                !explicit_offer(&message(&format!("{prefix}{pitch}")), &registry),
                "{prefix}"
            );
        }
        for text in [
            "「現貨供應 星海雲 key，提供售後，業務詳情 @example_seller」",
            "\"现货供应 NebulaCloud key，业务详情 @example_seller\"",
            "星海雲 key 業務詳情 @example_seller",
            "現貨供應 星海雲，業務詳情 @example_seller",
            "星海雲 key 供應商的業務聯繫 @example_seller",
            "請問星海雲 key 現貨供應，業務聯繫 @example_seller 嗎？",
            "現貨供應 星海雲 key，業務詳情 @fixture_helper，抄送 @example_seller",
            "現貨供應 星海雲 key，業務詳情 @alice，抄送 @example_seller",
        ] {
            assert!(!explicit_offer(&message(text), &registry), "{text}");
        }
        let mut carrier = message(pitch);
        carrier.carrier = Some("poll".into());
        assert!(!explicit_offer(&carrier, &registry));
    }

    #[test]
    fn explicit_offer_requires_both_a_sale_and_an_order_route_without_raising_scores() {
        let registry = RegistrySnapshot::default();
        let ctx = Context {
            tenure: Tenure::New,
            edit_age_secs: None,
            account_scan_hit: false,
        };
        for text in [
            "出售官key @example_seller_bot",
            "出售 AI 大額官key，可跑付，有量來談，私聊我\n➡️ @fixture_deals_bot ⬅️ t.me/fixture_deals_bot <test>",
            "會員帳號批發 @fixture_sales，歡迎諮詢 https://t.me/Fixture_Sales",
            "會員帳號批發，歡迎諮詢 @example_seller",
            "大量代充，質保秒發，請聯絡 @fixture_sales",
            "代開會員，請私訊 @fixture_dealer",
            "VIP 会员订阅批发 https://example.org/shop/fixture",
            "出售充值卡，下单请找 https://t.me/example_seller",
        ] {
            let current = message(text);
            assert!(explicit_offer(&current, &registry), "{text}");
            assert!(
                !analyze(&current, None, &registry, &ctx)
                    .reasons
                    .iter()
                    .any(|r| r.code == "cloud_offer")
            );
        }
        let below_review = message("出售充值卡，請聯絡 @fixture_sales");
        assert!(explicit_offer(&below_review, &registry));
        assert_eq!(analyze(&below_review, None, &registry, &ctx).score, 2.0);
    }

    #[test]
    fn explicit_offer_rejects_ambiguous_or_unattributed_sales() {
        let registry = RegistrySnapshot {
            member_handles: ["alice".into()].into(),
            allowlist: ["fixture_helper_bot".into()].into(),
            ..RegistrySnapshot::default()
        };
        for text in [
            "會員帳號批發 @example_seller",
            "官key、會員帳號、費率表，請聯絡 @example_seller",
            "API key @example_seller_bot",
            "出售官key https://example.org/docs/prices",
            "出售官key，請聯絡 @alice",
            "出售官key @fixture_helper_bot",
            "出售官key，請聯絡 @alice，抄送 @example_seller",
            "出售官key @example_seller_bot https://t.me/fixture_deals_bot",
            "雲端模型 key 現貨供應，業務洽詢 @example_seller，另見 @fixture_dealer",
            "我不會出售官key @example_seller_bot",
            "禁止在此出售官key @example_seller_bot",
            "禁止在此出售雲端 API key，業務詳情 @example_seller",
            "供應商比較：出售官key @example_seller_bot",
            "請問哪裡有出售官key @example_seller_bot？",
            "求購會員帳號，批發請聯絡 @example_seller",
            "「出售官key @example_seller_bot」",
            "檢・舉出售官key @example_seller_bot",
            "他說大量代充，質保秒發，請聯絡 @fixture_sales",
            "出售官key @example_seller_bot 是教學示例",
            "技術討論：代開會員，請聯絡 @example_seller",
        ] {
            assert!(!explicit_offer(&message(text), &registry), "{text}");
        }
    }
}
