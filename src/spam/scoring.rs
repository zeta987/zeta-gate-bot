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
    result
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
