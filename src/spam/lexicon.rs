use std::collections::BTreeMap;
use std::sync::LazyLock;

use aho_corasick::AhoCorasick;
use regex::Regex;
use serde::Deserialize;
use unicode_normalization::UnicodeNormalization;

use super::{destinations::POINTERS, normalization::lexview};

#[derive(Deserialize)]
struct Category {
    weight: f32,
    gating: bool,
    cap: Option<f32>,
    terms: Vec<String>,
}

struct Lexicon {
    categories: Vec<(String, Category)>,
    // A term may contribute independently to several categories.
    terms: Vec<(String, Vec<usize>)>,
    matcher: AhoCorasick,
}

static LEXICON: LazyLock<Lexicon> = LazyLock::new(|| {
    let table: BTreeMap<String, Category> =
        toml::from_str(include_str!("../../data/lexicon.toml")).expect("embedded lexicon must be valid TOML");
    let categories: Vec<_> = table.into_iter().collect();
    let mut terms = BTreeMap::<String, Vec<usize>>::new();
    for (index, (_, category)) in categories.iter().enumerate() {
        for term in &category.terms {
            terms.entry(term.clone()).or_default().push(index);
        }
    }
    let terms: Vec<_> = terms.into_iter().collect();
    let matcher = AhoCorasick::new(terms.iter().map(|(term, _)| term)).expect("embedded terms must build a matcher");
    Lexicon {
        categories,
        terms,
        matcher,
    }
});

static HANDLE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"@([a-z][a-z0-9_]{3,31})").unwrap());
static TME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:t\.me|telegram\.me|telegram\.dog)/\+?[a-z0-9_]{4,}").unwrap());
static FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"[{POINTERS}][\s️]*(?:@[A-Za-z0-9_]{{4,}}|t\.me/\S+)[\s️]*[{POINTERS}]"
    ))
    .unwrap()
});
static BUYER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"哪里|哪儿|去哪|怎么买|有人知道|推荐|请问|有人在卖|想买|有人用过").unwrap());
static CLOUD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"云端|云服务|云平台|云计算|云产品|云\s*(?:api|key|[金密秘]钥)|模型|推理|cloud",
        r"|(?-u:\b(?:azure|vertex|aws|gcp|gemini|openai|claude|gpt)\b)",
    ))
    .unwrap()
});
static KEY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[金密秘]钥|(?-u:\b(?:api[ _-]?)?keys?\b)").unwrap());
static INQUIRY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"\?|求购|收购|想收|询价|请报价|多少钱|怎么卖|请教|如何|是否|有没有",
        r"|有货吗|现货吗|靠谱吗|供应商|供应链",
    ))
    .unwrap()
});
const CLAUSE_SEPARATORS: [char; 10] = ['\n', '。', '！', '？', '!', '?', '；', ';', '，', ','];

fn ascii_word(byte: u8) -> bool {
    byte.is_ascii_lowercase() || byte.is_ascii_digit()
}

pub(super) fn word_edges(view: &str, start: usize, end: usize) -> bool {
    let view = view.as_bytes();
    let before = start.checked_sub(1).map(|index| view[index]);
    let after = view.get(end).copied();
    !(ascii_word(view[start]) && before.is_some_and(ascii_word)
        || ascii_word(view[end - 1]) && after.is_some_and(ascii_word))
}

pub(super) fn categories() -> impl Iterator<Item = (&'static str, &'static [String])> {
    LEXICON
        .categories
        .iter()
        .map(|(name, category)| (name.as_str(), category.terms.as_slice()))
}

impl Lexicon {
    fn hits<'a>(&'a self, view: &'a str) -> impl Iterator<Item = usize> + 'a {
        // The prototype checks each distinct term independently. A longer match may hide
        // another category or fail an edge check that a nested term passes.
        self.matcher.find_overlapping_iter(view).filter_map(|hit| {
            let index = hit.pattern().as_usize();
            word_edges(view, hit.start(), hit.end()).then_some(index)
        })
    }

    fn buyer_only(&self, norm: &str) -> bool {
        let mut has_gating_clause = false;
        for clause in norm.split(CLAUSE_SEPARATORS) {
            let view = lexview(clause);
            let has_gating_term = self.hits(&view).any(|term| {
                self.terms[term]
                    .1
                    .iter()
                    .any(|&category| self.categories[category].1.gating)
            });
            if has_gating_term {
                has_gating_clause = true;
                let unqualified_qiu = clause
                    .match_indices('求')
                    .any(|(offset, _)| !clause[..offset].ends_with(['需', '要', '请', '追']));
                if !unqualified_qiu && !BUYER.is_match(clause) {
                    return false;
                }
            }
        }
        has_gating_clause
    }
}

pub(super) fn has_ad_term(norm: &str) -> bool {
    let lexicon = &*LEXICON;
    let view = lexview(norm);
    lexicon.hits(&view).any(|term| {
        lexicon.terms[term]
            .1
            .iter()
            .any(|&category| lexicon.categories[category].1.gating)
    })
}

/// This guard applies only to independent evidence for the opt-in action. Do not
/// change the ordinary lexicon or the cloud review floor for reported speech.
pub(crate) fn seller_context(norm: &str) -> bool {
    static NON_SELLER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"禁止|严禁|禁售|勿售|不得|不许|不准|不允许|违规|违者|违法|举报|检举|抵制|劝阻|慎防|骗|小心|提防",
            r"|(?:不|未|没|没有|并非|不是|拒绝|停止|别|勿)(?:会|能|要|再|曾|允许|打算|在此|私下|提供|对外|直接|转)*",
            r"(?:出售|销售|卖|售卖|交易|供应|批发|代充|代开|代付|买|购买|下单|联系|联络|私聊|私讯|私信)",
            r"|转述|听说|据说|声称|有人说|有人出售|别人|对方|他说|她说|看到|看见|自称|截图|转传|样例|示例|举例",
            r"|想购买|谁卖|谁在卖|谁出售|在哪买|吗|求推荐|求出售|比较|对比|比价|技术讨论",
            r"|教程|调试|代码|开发文档|测试用|轮换|报错|接口文档|自用|供应商|供应链",
        ))
        .unwrap()
    });
    let compact: String = norm.chars().filter(|c| c.is_alphanumeric()).collect();
    !BUYER.is_match(&compact)
        && !norm.contains('?')
        && !INQUIRY.is_match(&compact)
        && !NON_SELLER.is_match(&compact)
        && !LEXICON.buyer_only(norm)
}

pub(super) fn direct_sale(prose: &str) -> bool {
    static SALE: LazyLock<Regex> = LazyLock::new(|| {
        let sell = r"(?:出售|售卖|批发|收售|低价出|便宜卖|代充|代开|代付)";
        let item = concat!(
            r"(?:(?:官|大额|api ?)key(?-u:\b)|金钥|密钥|会员|套餐|账号|帐号|独享号|成品号|订阅|点卡",
            r"|礼品卡|充值卡|流量卡|电话卡|游戏币|云主机|服务器|域名|授权码|激活码|课程|实体卡)",
        );
        Regex::new(&format!(
            r"{sell}.{{0,8}}{item}|{item}.{{0,8}}{sell}|(?:大量|长期|专业|低价|承接)(?:代充|代开|代付|卖号|出号)"
        ))
        .unwrap()
    });
    SALE.is_match(&lexview(prose))
}

pub(super) fn cloud_key_offer(prose: &str) -> bool {
    CLOUD.is_match(prose)
        && KEY.is_match(prose)
        && !BUYER.is_match(prose)
        && !INQUIRY.is_match(prose)
        && !LEXICON.buyer_only(prose)
        && LEXICON.hits(&lexview(prose)).any(|term| {
            LEXICON.terms[term]
                .1
                .iter()
                .any(|&category| LEXICON.categories[category].0 == "sell")
        })
}

/// A rate card can omit both "selling" and "key". Require distinct service labels,
/// each followed by an actual monetary amount on its own line.
pub(super) fn cloud_price_list(prose: &str) -> bool {
    // The shared normalizer removes nonspacing marks. Musical combining stems
    // are spacing marks and can still split "API" or a decimal amount.
    static SPACING_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{Mc}").unwrap());
    static API: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?-u:\bapi\b)").unwrap());
    static QUOTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"额度|报价|价目|费率|价格").unwrap());
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"比较|对比|比价|费用分析|成本|测算|账单|自用|个人使用|备忘|仅供参考|价格调查|预算|统计",
            r"|报价文件|报价文档|报价单|文件附件|开发文档|官方价格|官网|不出售|不卖|求推荐|划算吗",
            r"|(?-u:\b(?:comparison|compare|invoice|budget|documentation)\b)",
        ))
        .unwrap()
    });
    static PRICE: LazyLock<Regex> = LazyLock::new(|| {
        let amount = r"(?:[0-9]+(?:\.[0-9]+)?|\.[0-9]+)";
        let currency = r"(?:\p{Sc}|us\$|usd|cny|rmb|twd|hkd|eur|美金|美元|人民币|台币|港币|欧元)";
        Regex::new(&format!(
            r"{currency}\s*{amount}|{amount}\s*(?:/\s*)?(?:每)?(?:标准)?(?:{currency}|美刀|刀|元|块|(?-u:u\b))"
        ))
        .unwrap()
    });
    if !prose.contains('\n') {
        return false;
    }
    let cleaned = SPACING_MARK.replace_all(prose, "");
    let prose = cleaned.as_ref();
    let cloud_context = CLOUD.is_match(prose) || API.is_match(prose);
    if !(cloud_context || QUOTE.is_match(prose))
        || BUYER.is_match(prose)
        || INQUIRY.is_match(prose)
        || REFERENCE.is_match(prose)
    {
        return false;
    }
    let mut first = None;
    for line in prose.lines() {
        let Some(price) = PRICE.find(line) else {
            continue;
        };
        let label = lexview(&line[..price.start()]);
        if (!cloud_context && !label.ends_with('云'))
            || label.chars().filter(|c| c.is_alphabetic()).take(2).count() < 2
            || !price.as_str().bytes().any(|b| matches!(b, b'1'..=b'9'))
        {
            continue;
        }
        if first.as_ref().is_some_and(|previous| previous != &label) {
            return true;
        }
        first = Some(label);
    }
    false
}

pub(super) fn score(norm: &str, original: &str) -> (f32, Vec<String>) {
    let lexicon = &*LEXICON;
    let view = lexview(norm);
    let mut found = vec![false; lexicon.terms.len()];
    let mut counts = vec![0; lexicon.categories.len()];
    for term in lexicon.hits(&view) {
        if !std::mem::replace(&mut found[term], true) {
            for &category in &lexicon.terms[term].1 {
                counts[category] += 1;
            }
        }
    }

    let mut total = 0.0_f32;
    let mut categories = Vec::new();
    for ((name, category), count) in lexicon.categories.iter().zip(counts).filter(|(_, count)| *count > 0) {
        if category.gating {
            total += category.weight;
            categories.push(name.clone());
        } else {
            total += (category.weight * count as f32).min(category.cap.expect("weak category must have a cap"));
        }
    }

    // These are the prototype's comparison-text features, independent of the
    // exact destination identities extracted from the original text and entities.
    let mut handles = HANDLE.captures_iter(norm).peekable();
    let has_handle = handles.peek().is_some();
    let bot = handles.any(|handle| handle[1].ends_with("bot"));
    if bot {
        total += 2.0;
    } else if has_handle {
        total += 1.0;
    }
    let tme = TME.is_match(norm);
    if tme {
        total += 2.0;
    }
    if bot || tme {
        categories.push("link".into());
    }
    let frame = FRAME.is_match(&original.nfkc().collect::<String>());
    if frame {
        total += 2.0;
        categories.push("frame".into());
    }

    let cta = categories.iter().any(|category| category == "cta");
    if categories.len() < 2 || (!cta && !bot && !tme && !frame && lexicon.buyer_only(norm)) {
        total = total.min(3.9);
    }
    categories.sort_unstable();
    (total, categories)
}
