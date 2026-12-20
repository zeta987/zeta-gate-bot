//! Profile offer evidence and privacy checks for join assessments.

use std::sync::LazyLock;

use regex::Regex;

use super::{DestKind, Prepared, RegistrySnapshot, destinations, normalization, quotes};

pub(crate) struct Candidate {
    /// Local registry key. In particular, invite hashes are case-sensitive.
    pub(crate) destination: String,
    pub(crate) explicit_sale: bool,
    pub(crate) recruitment: bool,
}

// Restrict the general message scanner to a direct Telegram address. A post, redirect,
// query or phone-number link is not unambiguous evidence about the group or seller.
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)\A(?:@[a-z][a-z0-9_]{3,31}|(?:https?://)?(?:www\.)?(?:t\.me|telegram\.me|telegram\.dog)/",
        r"(?:(?:\+|joinchat/)[a-z0-9_-]+|[a-z][a-z0-9_]{3,31})/?)\z",
    ))
    .unwrap()
});

static EXCLUDE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"@|://|[a-z0-9]\.[a-z]|(?:\p{N}[\s().+-]*){5}|微信|电话|邮箱|手机号|(?-u:\b(?:wechat|whatsapp|email)\b)",
        r"|\?|(?m:^\s*>)|(?-u:\b(?:scam|phishing|fraud)\b)",
    ))
    .unwrap()
});

// These disclaimers do not negate a sale. Other negations must survive the
// privacy boundary by keeping the entire bio out of automated adjudication.
static INCIDENTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:严禁|禁止|禁|不准|不许|请勿|谢绝|不允许|杜绝)(?:发布|发|打|张贴)?广告",
        r"|不限量|不议价|不退换|不退货|本(?:帐|账)?号不回复",
    ))
    .unwrap()
});

// Also used for redaction. Keep these alternatives finite, with no free-text matches.
static NON_OFFER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"请问|想买|想购买|求购|求买|怎么买|多少钱|有货吗|哪里买|是否|有人卖|有人出售|谁出售|如何|哪里有",
        r"|骗|反诈|防诈|避雷|警告|警惕|小心|冒充|钓鱼|曝光|公益|慈善|引用|转发|原文",
        r"|举报|检举|投诉|报案|违规|违者|违法|请回报|请通报|劝阻|抵制|谨防|慎防",
        r"|禁|不|未|没|勿|别|拒绝|杜绝|谢绝|并非|从无|no(?:t|sale)|never|dont",
        r"|技术交流|技术讨论|开源|开发者|软件开发|系统开发|开发群|开发讨论|编程|学习群",
        r"|收货地址|收货人|已收货",
    ))
    .unwrap()
});

// Local evidence only. The kick extract also uses this finite vocabulary.
static TERMS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:严禁|禁止|禁|不准|不许|请勿|谢绝|不允许|杜绝)(?:发布|发|打|张贴)?广告",
        r"|(?P<sale>现货供应|长期供应|现货出售|出售|售卖|低价出|代开|代充)",
        r"|(?P<product>api ?key|官key|大额key|(?-u:\bkey\b)|金钥|密钥|账号|会员|服务器|云服务|云端服务",
        r"|流量卡|手机|电脑|配件|课程|套餐|订阅|代付服务)",
        r"|(?P<source>征集货源|征货源|求货源|寻找货源|招募供货商|招供货商|招供应商|收货|收购|找货源)",
        r"|(?P<trade>货源|供货|采购|批发|供应商|进货|取货|拿货)",
        r"|(?P<group>同[行业](?:经验)?交流|经验交流|经验分享|讨论组|交流群|交易群|对接群|进群|入群|加群|加入|群组|社群|群)",
        r"|(?P<contact>业务详情|业务咨询|下单请找|下单|订购|请洽|详询|联系|联络|私聊|私讯|私信|咨询|找我|客服)",
        r"|仅供交流|只交流|欢迎|同行|长期|大量|高价|低价|现货|售后|质保|直供|合作|对接|交易|广告|模型|云端|推理",
    ))
    .unwrap()
});

pub(crate) fn candidate(prepared: &Prepared, registry: &RegistrySnapshot) -> Option<Candidate> {
    let [dest] = prepared.destinations.as_slice() else {
        return None;
    };
    if prepared.carrier.is_some() || registry.exempts(dest) {
        return None;
    }
    match dest.kind {
        DestKind::Handle => {}
        DestKind::Tme
            if dest
                .value
                .strip_prefix("t.me/+")?
                .contains(|c: char| c.is_ascii_alphabetic()) => {}
        _ => return None,
    }
    let raw = &prepared.original;
    let visible = destinations::visible_occurrences(raw, &prepared.destinations);
    let [(span, _)] = visible.as_slice() else {
        return None;
    };
    if !ADDRESS.is_match(&raw[span.clone()]) || !quotes::spans(&prepared.norm).is_empty() {
        return None;
    }

    let before = normalization::normalize(&raw[..span.start]);
    let after = normalization::normalize(&raw[span.end..]);
    let prose: String = before
        .chars()
        .chain(after.chars())
        .filter(|c| c.is_alphanumeric())
        .collect();
    if EXCLUDE.is_match(&before) || EXCLUDE.is_match(&after) || NON_OFFER.is_match(&INCIDENTAL.replace_all(&prose, ""))
    {
        return None;
    }
    let (mut sale, mut product, mut contact) = (false, false, false);
    let (mut source, mut trade, mut group) = (false, false, false);
    for side in [&before, &after] {
        for term in TERMS.captures_iter(side) {
            sale |= term.name("sale").is_some();
            product |= term.name("product").is_some();
            contact |= term.name("contact").is_some();
            source |= term.name("source").is_some();
            trade |= term.name("trade").is_some();
            group |= term.name("group").is_some();
        }
    }
    let explicit_sale = sale && product && contact;
    let recruitment = source || (trade && (group || contact));
    (explicit_sale || recruitment).then(|| Candidate {
        destination: dest.value.clone(),
        explicit_sale,
        recruitment,
    })
}

pub(crate) struct KickCandidate {
    pub(crate) can_learn: bool,
    /// Requires a separate, current owner match and never authorizes a blacklist.
    pub(crate) paid_image_request: bool,
    /// Independent seller evidence for the kick-only, review-only threshold.
    pub(crate) independent_offer: bool,
    /// A direct sourcing request or order instruction, not a trade discussion group.
    pub(crate) solicitation: bool,
    // Only the original, stricter single-address candidate may supply an independent target.
    pub(crate) target: Option<String>,
}

// Validate the literal, visible link before masking it. Registry keys may
// discard credentials, query strings or fragments, so do not validate those.
fn external_link(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let Ok(url) = url::Url::parse(raw) else { return false };
    let Some(url::Host::Domain(host)) = url.host() else {
        return false;
    };
    let host = host.trim_end_matches('.');
    matches!(url.scheme(), "http" | "https")
        && !authority.is_empty()
        && !authority.contains('@')
        && host.contains('.')
        && !["t.me", "telegram.me", "telegram.dog"]
            .iter()
            .any(|&domain| host == domain || host.strip_suffix(domain).is_some_and(|prefix| prefix.ends_with('.')))
}

/// Check the intact wording before redaction can turn a buyer's update into a sales pitch.
pub(crate) fn buyer_update(prepared: &Prepared) -> bool {
    static BUYER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?:已(?:经)?|刚(?:刚)?|我(?:想|要|准备)?|想要|打算)(?:在此|完成)?(?:下单|购买|订购|付款|支付|收货|取货|签收)",
            r"|(?:下单|购买|订购|付款|支付)(?:了|过|成功|完成)|(?:等候?|等待|待|准备|正在)(?:收货|取货|发货|到货|配送|签收)",
            r"|(?:取货|收货|到货|发货|配送|物流|签收)(?:通知|提醒|进度|状态|查询|地址|编号|码)|订单(?:编号|查询|状态|进度)",
        )).unwrap()
    });
    BUYER.is_match(&prepared.dense)
}

static KICK_TERMS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        concat!(
            r"{}|(?P<order>购买|下单购买|立即订购|购买请找)|(?P<recruit>招募代理|招代理|招商加盟|招收代理)",
            r"|(?P<route>频道|群聊|主页|点此|点击|进频道|联系我)",
            r"|(?P<goods>商品|产品|服务商|游戏币|点卡|充值卡|礼品卡|独享号|成品号|机场订阅|代理服务)",
            r"|(?P<service>中转|(?-u:\b(?:api|vip)\b))",
        ),
        TERMS.as_str()
    ))
    .unwrap()
});
static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)密码|验证码|口令|助记词|私钥|银行卡|身份证|护照|(?:password|secret|token|otp)\b|\bsk-|(?:api[ _-]?key)\s*[:=]|\b(?:tel|sms|mailto|tg):").unwrap()
});

// A bounded price and a request for images are separate local signals.
static IMAGE_RATE: LazyLock<Regex> = LazyLock::new(|| {
    let formal = r"[壹贰貳叁参參肆伍陆陸柒捌玖拾][零壹贰貳叁参參肆伍陆陸柒捌玖拾佰仟万]{0,8}";
    let amount = format!(r"(?:[1-9][0-9]{{0,3}}|[一二三四五六七八九十][零一二三四五六七八九十百千万]{{0,8}}|{formal})");
    let unit = r"(?:每(?:一|壹)?张|单张|一张|壹张|每幅|一幅|每图|按张)";
    let currency = r"(?:元|圆|块|台币|人民币|美金|美元|美刀|u\b)";
    let price = format!(r"(?:{amount}\s*{currency}|{formal}[拾佰仟万])");
    Regex::new(&format!(
        r"{unit}\s*(?:图|照片)?\s*(?:出价|报价|价格|稿酬|酬金|给|付|收|价)?\s*[:：]?\s*{price}|{price}\s*(?:{unit}|[/／]\s*张)"
    )).unwrap()
});
static IMAGE_REQUEST: LazyLock<Regex> = LazyLock::new(|| {
    let quality = r"(?:高清|高画质|高质量|高分辨率|高解析度|高像素|超清|清晰)";
    let image = r"(?:图片|照片|相片|原图|图像|大图|图|照)";
    // Elliptical requests omit the image noun. Require both a quality condition
    // and an invitation, so a description such as “画质好的来源” is insufficient.
    let condition = r"(?:像素|画质|清晰度|解析度|分辨率)\s*(?:够)?(?:高|好)";
    let invitation = r"(?:来|来?(?:找我|私[讯信]我?|联[系络]我))(?:$|[\s,。!、…])";
    Regex::new(&format!(
        r"(?:征集|求|需|须|要|只收|收|请发|请提供|要求)\s*{quality}\s*的?{image}|{image}\s*(?:必须|要求|需要|需|须|要|限)\s*{quality}|{condition}[\s,、→]*(?:符合(?:条件|要求|标准)?|合格)?(?:的|者)[\s,、]*(?:请|就|可以)?{invitation}"
    )).unwrap()
});

fn kick_parts(prepared: &Prepared) -> Option<Vec<(String, Option<&'static str>)>> {
    // Keep every visible route's position, excluding link contents from local term matching.
    let raw = &prepared.original;
    let mut visible = destinations::visible_occurrences(raw, &prepared.destinations);
    visible.sort_by_key(|(span, _)| span.start);
    if prepared.destinations.iter().any(|dest| {
        !visible
            .iter()
            .any(|(_, shown)| shown.kind == dest.kind && shown.value == dest.value)
    }) {
        return None;
    }
    let mut start = 0;
    let mut parts = Vec::new();
    for (span, dest) in visible {
        let literal = raw.get(span.clone())?;
        let marker = match dest.kind {
            DestKind::Url if external_link(literal) => "[external link]",
            DestKind::Handle if ADDRESS.is_match(literal) => "[Telegram contact]",
            DestKind::Tme
                if ADDRESS.is_match(literal)
                    && dest
                        .value
                        .strip_prefix("t.me/+")?
                        .contains(|c: char| c.is_ascii_alphabetic()) =>
            {
                "[private Telegram invite]"
            }
            _ => return None,
        };
        parts.push((normalization::normalize(raw.get(start..span.start)?), Some(marker)));
        start = span.end;
    }
    parts.push((normalization::normalize(&raw[start..]), None));
    Some(parts)
}

fn checked_bio_parts(prepared: &Prepared) -> Option<Vec<(String, Option<&'static str>)>> {
    static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"@|://|[a-z0-9]\.[a-z]|(?:\p{N}[\s().+-]*){5}|微信|电话|邮箱|手机号|信用卡|地址[:：]",
            r"|(?-u:\b(?:wechat|whatsapp|email|phone|passcode|bearer|credentials?)\b)",
        ))
        .unwrap()
    });
    if prepared.carrier.is_some() || SENSITIVE.is_match(&prepared.norm) {
        return None;
    }
    let parts = kick_parts(prepared)?;
    (!parts.iter().any(|(part, _)| PRIVATE.is_match(part))).then_some(parts)
}

/// Check the entire eligible bio, including URL parameters absent from local evidence.
pub(crate) fn can_send_join_bio(prepared: &Prepared) -> bool {
    static PRIVATE_RAW: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?-u:\b(?:bearer|credentials?|passcode)\b)|(?:auth|key|pwd|passwd|session|sig|signature)\s*[:=]",
            r"|aiza[a-z0-9_-]{35}|[0-9]{8,10}:[a-z0-9_-]{35}|-----begin [a-z ]*private key",
            r"|[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}",
        ))
        .unwrap()
    });
    !prepared.destinations.is_empty() && !PRIVATE_RAW.is_match(&prepared.norm) && checked_bio_parts(prepared).is_some()
}

/// Local extract for kick eligibility. Its terms alone cannot authorize learning or a block.
pub(crate) fn redact_kick_bio(prepared: &Prepared) -> String {
    const OMITTED: &str = "[sensitive content omitted]";
    const UNKNOWN: &str = "[no recognized content]";
    static DISPLAY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(concat!(
            r"(?P<image_rate>{})|(?P<image_request>{})|{}|禁止|请勿|不会|不是卖家|不是|没有|不卖|不提供|非广告|已下单|已购买|等待收货|等候收货|取货通知",
            r"|{}|询问|哪里|什么|怎么|请教|吗|求助|聊天|讨论|闲聊|交流|分享|学习|你好|兴趣|日常",
            r"|提供服务|接单|代购|代办|代理|销售|租售|报价|优惠|加我|洽询",
            r"|(?-u:\b(?:hi|hello|chat|discussion|sharing|how|what|where|buy|sell|selling|services?|contact|dm|no|not|warning|scam)\b)|\?",
        ), IMAGE_RATE.as_str(), IMAGE_REQUEST.as_str(), KICK_TERMS.as_str(), NON_OFFER.as_str())).unwrap()
    });
    let Some(parts) = checked_bio_parts(prepared) else {
        return OMITTED.into();
    };
    let mut text = String::new();
    let mut remaining = 4096;
    for (part, marker) in &parts {
        let words = DISPLAY.captures_iter(part).map(|m| {
            if m.name("image_rate").is_some() {
                "[per-image price] [quoted amount]"
            } else if m.name("image_request").is_some() {
                "[high-resolution image request]"
            } else {
                m.get(0).unwrap().as_str()
            }
        });
        for word in words.chain(*marker) {
            let word = if word == "?" { "[question]" } else { word };
            let size = word.chars().count() + usize::from(!text.is_empty());
            if size > remaining {
                return text;
            }
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(word);
            remaining -= size;
        }
    }
    if text.is_empty() { UNKNOWN.into() } else { text }
}

/// URL keys may be more specific than the allowlisted host. A mixed bio must
/// not expose exempt destinations alongside a non-exempt route.
pub(crate) fn has_exempt_route(prepared: &Prepared, registry: &RegistrySnapshot) -> bool {
    prepared.destinations.iter().any(|d| {
        registry.exempts(d) || destinations::url_host_key(d).is_some_and(|host| registry.allowlist.contains(&host))
    })
}

/// Wider evidence for human removals and explicitly taught status matches.
/// Ordinary joins still require the stricter single-address candidate.
pub(crate) fn kick_candidate(prepared: &Prepared, registry: &RegistrySnapshot) -> Option<KickCandidate> {
    if buyer_update(prepared)
        || super::excluded_offer(prepared)
        || SENSITIVE.is_match(&prepared.norm)
        || has_exempt_route(prepared, registry)
    {
        return None;
    }
    let parts = kick_parts(prepared)?;
    let telegram = prepared
        .destinations
        .iter()
        .any(|d| matches!(d.kind, DestKind::Handle | DestKind::Tme));
    let prose: String = parts
        .iter()
        .flat_map(|(part, _)| part.chars())
        .filter(|c| c.is_alphanumeric())
        .collect();
    if parts.iter().any(|(part, _)| EXCLUDE.is_match(part)) || NON_OFFER.is_match(&INCIDENTAL.replace_all(&prose, "")) {
        return None;
    }
    let (mut sale, mut product, mut order, mut contact) = (false, false, false, false);
    let (mut recruit, mut trade, mut group) = (false, false, false);
    let (mut receipt, mut commercial) = (false, false);
    let (mut service, mut agency) = (false, false);
    for (part, _) in &parts {
        for term in KICK_TERMS.captures_iter(part) {
            sale |= term.name("sale").is_some();
            agency |= matches!(&term[0], "代开" | "代充");
            service |= term.name("service").is_some();
            product |= term.name("product").is_some() || term.name("goods").is_some();
            let ordering = term.name("order").is_some() || matches!(&term[0], "下单" | "订购" | "下单请找");
            order |= ordering;
            contact |= !ordering && term.name("contact").is_some() || term.name("route").is_some();
            // Receiving a parcel or mentioning a purchase does not solicit suppliers.
            // A bare contact alongside those words is not independent evidence either.
            let ambiguous = matches!(&term[0], "收货" | "收购");
            receipt |= ambiguous;
            commercial |= matches!(&term[0], "大量" | "高价" | "长期");
            recruit |= !ambiguous && term.name("source").is_some() || term.name("recruit").is_some();
            trade |= term.name("trade").is_some();
            group |= term.name("group").is_some();
        }
    }
    let selling = sale && super::seller_context(&prose);
    let paid_image_request = !prepared.destinations.is_empty()
        && parts.iter().any(|(part, _)| IMAGE_RATE.is_match(part))
        && parts.iter().any(|(part, _)| IMAGE_REQUEST.is_match(part))
        && super::seller_context(&prose);
    let independent_offer = selling
        && (product || service || agency)
        && (telegram || !prepared.destinations.is_empty() && contact)
        && !receipt;
    let solicitation = (recruit || order && contact) && super::seller_context(&prose);
    let can_learn = selling && (product || service || contact || telegram)
        || order && contact
        || recruit
        || trade && (contact || group)
        || receipt && commercial && (product || trade || contact);
    // A single address plus an ambiguous receipt term qualifies at join time.
    // Never turn that combination into a reusable independent destination.
    if can_learn
        && !receipt
        && let Some(offer) = candidate(prepared, registry)
    {
        let target = match prepared.destinations[0].kind {
            DestKind::Handle => format!("@{}", offer.destination),
            DestKind::Tme => offer.destination,
            _ => return None,
        };
        return Some(KickCandidate {
            can_learn: true,
            paid_image_request,
            independent_offer,
            solicitation,
            target: Some(target),
        });
    }
    (sale || product || service || order || contact || recruit || trade || group || receipt || paid_image_request)
        .then_some(KickCandidate {
            can_learn,
            paid_image_request,
            independent_offer,
            solicitation,
            target: None,
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Authored;
    use crate::spam::prepare;

    fn bio(text: &str) -> Prepared {
        prepare(&Authored {
            text: text.into(),
            ..Authored::default()
        })
    }

    #[test]
    fn image_requests_mask_price_and_require_a_real_solicitation_and_route() {
        let registry = RegistrySnapshot::default();
        for (raw, target) in [
            (
                "Example 徵集高畫質圖片，每幅報價壹佰元 @example_gallery",
                "[Telegram contact]",
            ),
            (
                "需高清照片，单张出价八十元 https://example.org/gallery",
                "[external link]",
            ),
            ("图片要求清晰，75元/张 https://example.org/album", "[external link]"),
        ] {
            let prepared = bio(raw);
            let redacted = redact_kick_bio(&prepared);
            assert_eq!(
                redacted,
                format!("[high-resolution image request] [per-image price] [quoted amount] {target}")
            );
            let found = kick_candidate(&prepared, &registry).unwrap();
            assert!(found.paid_image_request && !found.independent_offer && !found.can_learn);
            assert!(found.target.is_none());
        }
        for raw in [
            "徵集高畫質圖片，每張壹佰元",
            "活動照片，每張壹佰元 @example_gallery",
            "徵集高畫質圖片 @example_gallery",
            "請問需要高清照片，每張壹佰元 @example_gallery",
            "請勿相信徵集高畫質圖片，每張壹佰元 @example_gallery",
            "徵集高畫質圖片 https://example.org/每張壹佰元",
            "每張壹佰元 https://example.org/徵集高畫質圖片",
        ] {
            assert!(
                !kick_candidate(&bio(raw), &registry).is_some_and(|c| c.paid_image_request),
                "{raw}"
            );
        }
    }

    #[test]
    fn elliptical_image_requests_still_require_a_rate_and_eligible_contact() {
        let registry = RegistrySnapshot::default();
        for raw in [
            "像素夠高的請找我，每張陸拾元 @example_art",
            "畫質好的來私訊，每幅捌拾元 @example_art",
            "清晰度高者請私信，單張伍拾元 @example_art",
            "解析度高，符合條件者來，每張玖拾元 @example_art",
        ] {
            let prepared = bio(raw);
            assert_eq!(
                redact_kick_bio(&prepared),
                "[high-resolution image request] [per-image price] [quoted amount] [Telegram contact]",
                "{raw}"
            );
            assert!(
                kick_candidate(&prepared, &registry)
                    .is_some_and(|c| c.paid_image_request && !c.independent_offer && c.target.is_none()),
                "{raw}"
            );
        }
        for raw in [
            "畫質好的來私訊 @example_art",
            "像素夠高的請找我，每張陸拾元",
            "請問清晰度高者請私信，每張伍拾元 @example_art",
            "小心詐騙，畫質好的來私訊，每幅捌拾元 @example_art",
            "畫質好的來源，每張玖拾元 @example_art",
            "解析度高，每張伍拾元 @example_art",
        ] {
            assert!(
                !kick_candidate(&bio(raw), &registry).is_some_and(|c| c.paid_image_request),
                "{raw}"
            );
        }
    }

    #[test]
    fn rotated_copy_rejects_private_data_and_unverified_routes() {
        for raw in [
            "出售會員",
            "出售會員 密碼 example @example_shop",
            "出售會員 API key=example @example_shop",
            "出售會員 +886900000000 @example_shop",
            "出售會員 user@example.com @example_shop",
            "出售會員 https://example.org/shop?token=example",
            "出售會員 https://example.org/shop?signature=example",
            "出售會員 https://example.org/shop?recipient=user@example.org",
            "出售會員 https://user@example.org/shop",
            "出售會員 https://example.org/news @",
        ] {
            assert!(!can_send_join_bio(&bio(raw)), "{raw}");
        }
    }

    #[test]
    fn rotated_copy_privacy_check_does_not_depend_on_the_kick_extract() {
        for raw in [
            "招募兼職每天三百元 @example_other",
            "收高清照片，每張123元 https://t.me/+Fake_invite-12345",
            "出售會員 https://example.org/news?item=34 @example_shop",
            &format!("{} 長期出售會員 @example_x", "每張1元".repeat(300)),
        ] {
            assert!(can_send_join_bio(&bio(raw)), "{raw}");
        }
    }

    #[test]
    fn redaction_is_independent_of_eligibility_and_keeps_questions_and_negations() {
        for (raw, expected) in [
            (
                "Alice 請問 @example_shop 有在出售 VIP 會員嗎？",
                "请问 [Telegram contact] 出售 vip 会员 吗 [question]",
            ),
            ("我不出售 API key，只交流", "不 出售 api key 只交流"),
            ("你好，我是 Alice，平時喜歡技術交流", "你好 技术交流"),
            (
                "Example Person 提供服務，接單 @example_shop",
                "提供服务 接单 [Telegram contact]",
            ),
            ("已下單，等待收貨 @example_store", "已下单 等待收货 [Telegram contact]"),
            ("Example Person 🪴", "[no recognized content]"),
        ] {
            let input = bio(raw);
            assert!(kick_candidate(&input, &RegistrySnapshot::default()).is_none(), "{raw}");
            assert_eq!(redact_kick_bio(&input), expected, "{raw}");
        }
    }

    #[test]
    fn redaction_omits_sensitive_values_and_never_treats_link_contents_as_bio_terms() {
        for raw in [
            "Alice 會員 密碼 example",
            "客服驗證碼 123456",
            "聯絡 user@example.org",
            "API key=example",
            "服務 +886900000000",
            "代開 https://user@example.org/shop",
            "VIP https://example.org/?token=example",
        ] {
            assert_eq!(redact_kick_bio(&bio(raw)), "[sensitive content omitted]", "{raw}");
        }
        let redacted = redact_kick_bio(&bio(
            "Alice https://example.org/出售?item=代开#联系 @example_store https://t.me/+Fake_invite",
        ));
        assert_eq!(redacted, "[external link] [Telegram contact] [private Telegram invite]");
        let large = redact_kick_bio(&bio(&"會員 @example_shop ".repeat(300)));
        assert!(!large.is_empty() && large.chars().count() <= 4096);
        assert!(!large.contains(['@', '/', ':', '.']) && !large.chars().any(char::is_numeric));
        assert!(large.ends_with("会员") || large.ends_with("[Telegram contact]"));
    }

    #[test]
    fn wider_kick_evidence_does_not_change_join_candidates_or_learn_individual_addresses() {
        let registry = RegistrySnapshot::default();
        for (raw, expected, can_learn) in [
            (
                "Example Person 代开会员 请联系 @example_shop 或 @example_store",
                "代开 会员 联系 [Telegram contact] [Telegram contact]",
                true,
            ),
            (
                "代开 @example_shop https://t.me/+Fake_invite",
                "代开 [Telegram contact] [private Telegram invite]",
                true,
            ),
            ("Example Person 購買聯繫客服", "购买 联系 客服", true),
            ("交流群 @example_shop", "交流群 [Telegram contact]", false),
            ("官key https://t.me/example_shop", "官key [Telegram contact]", false),
            ("客服 @example_shop", "客服 [Telegram contact]", false),
            ("Example Person 會員", "会员", false),
            ("Example Person 群組", "群组", false),
        ] {
            let input = bio(raw);
            assert!(candidate(&input, &registry).is_none(), "{raw}");
            let found = kick_candidate(&input, &registry).unwrap_or_else(|| panic!("{raw}"));
            assert_eq!(redact_kick_bio(&input), expected, "{raw}");
            assert_eq!(found.can_learn, can_learn, "{raw}");
            assert!(found.target.is_none(), "{raw}");
        }
    }

    #[test]
    fn kick_masks_mixed_external_links_and_contacts_before_extracting_product_terms() {
        let registry = RegistrySnapshot::default();
        let input = bio(
            "Alice 代開 VIP 會員 API 中轉，請聯絡 @example_shop 或 @example_store https://example.org/private?item=34#channel",
        );
        let found = kick_candidate(&input, &registry).unwrap();
        assert_eq!(
            redact_kick_bio(&input),
            "代开 vip 会员 api 中转 联络 [Telegram contact] [Telegram contact] [external link]"
        );
        assert!(found.can_learn && found.independent_offer && found.target.is_none());
        assert!(candidate(&input, &registry).is_none());
        let input = bio("出售 API key，請私訊 http://example.org/shop?ref=abc#checkout");
        let found = kick_candidate(&input, &registry).unwrap();
        assert_eq!(redact_kick_bio(&input), "出售 api key 私讯 [external link]");
        assert!(found.can_learn && found.independent_offer && found.target.is_none());
        let input = bio("代開 VIP 會員，請聯絡 @example_shop");
        let found = kick_candidate(&input, &registry).unwrap();
        assert_eq!(redact_kick_bio(&input), "代开 vip 会员 联络 [Telegram contact]");
        assert!(found.independent_offer);
        assert_eq!(found.target.as_deref(), Some("@example_shop"));
    }

    #[test]
    fn a_perfect_verdict_still_needs_local_commercial_evidence() {
        let registry = RegistrySnapshot::default();
        for text in [
            "API 中轉 VIP 客服 @example_shop https://example.org/news",
            "群聊 群聊 群聊 @example_group",
            "看到代開 VIP 請聯絡 @example_shop",
            "VIP 會員 @example_shop @example_store",
            "API https://example.org/出售?item=代开#联系",
            "交流 API 文件 https://example.org/wiki",
            "帳號通知，請聯絡客服 @example_shop",
        ] {
            let found = kick_candidate(&bio(text), &registry).unwrap_or_else(|| panic!("{text}"));
            assert!(
                !found.can_learn && !found.independent_offer && found.target.is_none(),
                "{text}"
            );
            assert!(!redact_kick_bio(&bio(text)).contains("example"), "{text}");
        }
        let masked = redact_kick_bio(&bio("API https://example.org/出售?item=代开#联系"));
        assert_eq!(masked, "api [external link]");
        for text in [
            "rapid viper @example_shop",
            "https://example.org/出售?item=代开#联系",
            "你好你好你好",
        ] {
            assert!(kick_candidate(&bio(text), &registry).is_none(), "{text}");
        }
    }

    #[test]
    fn sourcing_requires_a_request_from_the_author_for_status_enforcement() {
        let registry = RegistrySnapshot::default();
        for (raw, expected) in [
            ("採購部門，請聯絡 @example_office", false),
            ("有人招募代理嗎 @example_office", false),
            ("拿貨討論組，同業經驗分享 @example_office", false),
            ("招募代理，請聯絡 @example_office", true),
            ("徵集貨源 @example_office", true),
        ] {
            let offer = kick_candidate(&bio(raw), &registry).unwrap();
            assert_eq!(offer.solicitation, expected, "{raw}");
            assert!(!offer.independent_offer && !offer.paid_image_request, "{raw}");
        }
    }

    #[test]
    fn kick_sourcing_needs_corroboration_even_when_the_join_candidate_has_an_address() {
        let registry = RegistrySnapshot::default();
        let receipt = bio("等待收貨 @example_shop");
        assert!(candidate(&receipt, &registry).is_some());
        assert!(kick_candidate(&receipt, &registry).is_none());
        for raw in ["下單 @example_shop", "購買 @example_shop", "收購 @example_shop"] {
            let weak = kick_candidate(&bio(raw), &registry).unwrap();
            assert!(!weak.can_learn && weak.target.is_none(), "{raw}");
        }
        let commercial = kick_candidate(&bio("高價收購手機，請聯絡 @example_shop"), &registry).unwrap();
        assert!(commercial.can_learn && commercial.target.is_none());
        for raw in ["徵集貨源 @example_shop", "代開會員，請聯絡 @example_shop"] {
            let strong = kick_candidate(&bio(raw), &registry).unwrap();
            assert!(strong.can_learn, "{raw}");
            assert_eq!(strong.target.as_deref(), Some("@example_shop"));
        }
        let mut carrier = bio("徵集貨源 @example_shop");
        carrier.carrier = Some("contact".into());
        assert!(kick_candidate(&carrier, &registry).is_none());
    }

    #[test]
    fn kick_evidence_rejects_private_or_unverified_material_even_with_sales_terms() {
        let registry = RegistrySnapshot {
            member_handles: ["alice".into()].into(),
            allowlist: ["example_bot".into()].into(),
            ..Default::default()
        };
        for raw in [
            "Alice @example_shop https://t.me/example_store",
            "購買聯絡客服 @example_shop @Alice",
            "代開 @example_shop https://t.me/example_bot",
            "代開 @example_shop https://user@example.org/shop",
            "代開 @example_shop ftp://example.org/shop",
            "代開 @example_shop https://t.me/share/url?url=x",
            "代開 @example_shop https://example.org/shop?token=fixture",
            "代開 @example_shop https://t.me/example_shop?start=anything",
            "代開 https://t.me/+886900000000",
            "代開 @example_shop user@example.com",
            "購買聯絡客服 +886900000000",
            "購買聯絡客服 密碼",
            "請勿購買聯繫客服",
            "提醒大家，代開會員 @example_shop @example_store",
            "「代開會員 @example_shop @example_store」",
            "不代開會員 @example_shop @example_store",
            "詐騙舉報 代開 @example_shop",
            "無關內容",
        ] {
            assert!(kick_candidate(&bio(raw), &registry).is_none(), "{raw}");
        }
    }

    #[test]
    fn sourcing_groups_with_disclaimers_keep_the_case_sensitive_invite_key() {
        let registry = RegistrySnapshot::default();
        for (topic, policy) in [
            ("拿\u{e01ab}貨討論組，同業經驗分享", "禁發廣告"),
            ("取貨經驗交流", "禁廣告"),
            ("供货采购群", "不准发广告"),
            ("批发货源，同行经验交流", "禁止发布广告"),
        ] {
            let input = bio(&format!(
                "我是測試員 Alice，住在虛構小鎮\nXY{topic}ZX {policy} https://t.me/+AbC_fIx-42"
            ));
            let found = candidate(&input, &registry).unwrap();
            assert_eq!(found.destination, "t.me/+AbC_fIx-42");
            assert!(found.recruitment && !found.explicit_sale);
        }
    }

    #[test]
    fn sale_needs_a_product_and_a_contact_instruction() {
        let registry = RegistrySnapshot::default();
        let input = bio("Example Person 出\u{fe0b}售 API key，請私訊 @Example_Seller");
        let found = candidate(&input, &registry).unwrap();
        assert!(found.explicit_sale && !found.recruitment);
        assert_eq!(found.destination, "example_seller");

        let group = candidate(&bio("徵貨源 https://t.me/Fixture_Group"), &registry).unwrap();
        assert_eq!(group.destination, "fixture_group");
        assert!(group.recruitment && !group.explicit_sale);
    }

    #[test]
    fn rejects_prohibitions_reports_and_buyers_before_extracting_sales_terms() {
        let registry = RegistrySnapshot::default();
        for text in [
            "禁止出售 API key，違者請私訊 @example_seller",
            "我不會出售 API key，有問題請私訊 @example_seller",
            "禁止在此出售 API key，請私訊 @example_seller",
            "我從沒有對外出售過 API key，問題請聯絡 @example_seller",
            "請不要透過私人管道向出售 API key 的人下單 @example_seller",
            "禁\u{e01ab}止：出售 API key，請聯絡 @example_seller",
            "不准私下出售會員，請私訊 @example_seller",
            "禁售清單：代充會員，聯絡 @example_seller",
            "請勿售賣 API key，請私訊 @example_seller",
            "嚴禁交易，供貨交流群 https://t.me/+AbC_fIx-42",
            "禁止 API key 买卖，出售账号请联系 @example_seller",
            "出售 API key，請私訊 @example_seller 舉・報",
            "违\u{fe0b}规回报：出售 API key 请联系 @example_seller",
            "出售 API key，檢_舉請私訊 @example_seller",
            "請勿相信出售 API key 的私訊 @example_seller",
            "想 購 買 API key，有人出售請私訊 @example_seller",
            "求\u{fe0b}购会员，有出售的请联系 @example_seller",
            "出售 API key，請勿私訊 @example_seller",
        ] {
            assert!(candidate(&bio(text), &registry).is_none(), "{text}");
        }
    }

    #[test]
    fn unrelated_negation_and_ad_free_slogans_preserve_the_offer() {
        let registry = RegistrySnapshot::default();
        for text in [
            "不限量，出售 API key，不議價，請私訊 @example_seller",
            "代充会员，售后不退换，请联系 @example_seller",
        ] {
            let found = candidate(&bio(text), &registry).unwrap();
            assert!(found.explicit_sale && !found.recruitment, "{text}");
        }
        let found = candidate(&bio("嚴禁發廣告，供貨交流討論組 https://t.me/+AbC_fIx-42"), &registry).unwrap();
        assert!(found.recruitment && !found.explicit_sale);
    }

    #[test]
    fn excludes_ambiguous_contacts_and_exempt_registry_keys() {
        let registry = RegistrySnapshot {
            allowlist: ["t.me/+AbC_fIx-42".into()].into(),
            member_handles: ["alice".into()].into(),
            ..RegistrySnapshot::default()
        };
        for address in [
            "https://t.me/joinchat/AbC_fIx-42",
            "@Alice",
            "@example_seller @fixture_group",
            "@example_seller @example_seller",
            "@example_seller https://example.org",
            "@example_seller user@example.com",
            "@example_seller +886900000000",
            "https://t.me/+886900000000",
            "https://t.me/example_seller/12",
            "https://t.me/example_seller?start=fixture",
            "https://example.org",
        ] {
            let input = bio(&format!("出售 API key 請聯繫 {address}"));
            assert!(candidate(&input, &registry).is_none(), "{address}");
        }
    }

    #[test]
    fn excludes_invitations_buyers_and_noncommercial_context() {
        for message in [
            "就要一起努力！歡迎加入，禁發廣告",
            "同業經驗分享討論組，禁廣告",
            "貨源管理系統開發討論組",
            "拿貨公益群，禁止廣告",
            "貨源交易反詐群",
            "请问哪里有出售 API key，想联系卖家？",
            "「出售 API key，聯繫我」",
            "提供雲端服務的工程師，歡迎聯繫",
            "出售，請私聊",
            "出售 API key",
            "採購部門",
        ] {
            let input = bio(&format!("{message} https://t.me/+AbC_fIx-42"));
            assert!(candidate(&input, &RegistrySnapshot::default()).is_none(), "{message}");
        }
    }
}
