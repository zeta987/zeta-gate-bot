//! Independent commercial evidence from a profile bio. Only the redacted text may leave the bot.

use std::sync::LazyLock;

use regex::Regex;

use super::{DestKind, Prepared, RegistrySnapshot, destinations, normalization, quotes};

pub(crate) struct Candidate {
    pub(crate) text: String,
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

// Keep the model input extractive. Every branch matches only a finite vocabulary,
// never arbitrary surrounding names, introductions, identifiers or contact strings.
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
    let marker = match dest.kind {
        DestKind::Handle => "[Telegram contact]",
        DestKind::Tme
            if dest
                .value
                .strip_prefix("t.me/+")?
                .contains(|c: char| c.is_ascii_alphabetic()) =>
        {
            "[private Telegram invite]"
        }
        _ => return None,
    };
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
    let mut text = Vec::new();
    let (mut sale, mut product, mut contact) = (false, false, false);
    let (mut source, mut trade, mut group) = (false, false, false);
    for (index, side) in [&before, &after].into_iter().enumerate() {
        if index == 1 {
            text.push(marker);
        }
        for term in TERMS.captures_iter(side) {
            sale |= term.name("sale").is_some();
            product |= term.name("product").is_some();
            contact |= term.name("contact").is_some();
            source |= term.name("source").is_some();
            trade |= term.name("trade").is_some();
            group |= term.name("group").is_some();
            text.push(term.get(0)?.as_str());
        }
    }
    let explicit_sale = sale && product && contact;
    let recruitment = source || (trade && (group || contact));
    (explicit_sale || recruitment).then(|| Candidate {
        text: text.join(" "),
        destination: dest.value.clone(),
        explicit_sale,
        recruitment,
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
    fn sourcing_groups_keep_their_disclaimer_but_not_the_invite_or_introduction() {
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
            assert!(found.text.contains(&normalization::normalize(policy)));
            assert!(found.text.ends_with("[private Telegram invite]"));
            for private in ["alice", "测试员", "小镇", "xy", "zx", "t.me", "abc", "42"] {
                assert!(!found.text.to_lowercase().contains(private));
            }
        }
    }

    #[test]
    fn sale_needs_a_product_and_a_contact_instruction() {
        let registry = RegistrySnapshot::default();
        let input = bio("Example Person 出\u{fe0b}售 API key，請私訊 @Example_Seller");
        let found = candidate(&input, &registry).unwrap();
        assert!(found.explicit_sale && !found.recruitment);
        assert_eq!(found.destination, "example_seller");
        assert_eq!(found.text, "出售 api key 私讯 [Telegram contact]");

        let group = candidate(&bio("徵貨源 https://t.me/Fixture_Group"), &registry).unwrap();
        assert_eq!(group.destination, "fixture_group");
        assert_eq!(group.text, "征货源 [Telegram contact]");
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
        assert!(found.text.contains("严禁发广告"));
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
