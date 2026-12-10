//! Complete ISO 3166-1 alpha-2 bilingual (English and Simplified Chinese) country name table.
//!
//! Includes all 249 officially assigned ISO 3166-1 alpha-2 country and territory codes plus
//! the 7 exceptionally reserved / user-assigned codes emitted by `country-boundaries`
//! (`AC`, `CP`, `DG`, `EA`, `IC`, `TA`, `XK`).

/// Bilingual country or territory names for an ISO 3166-1 alpha-2 code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CountryNames {
    /// Common English name.
    pub en: &'static str,
    /// Standard Simplified Chinese name.
    pub zh: &'static str,
}

impl CountryNames {
    const fn new(en: &'static str, zh: &'static str) -> Self {
        Self { en, zh }
    }
}

/// Looks up bilingual English and Simplified Chinese names by ISO 3166-1 alpha-2 code.
///
/// The lookup is ASCII case-insensitive (e.g. `"cn"`, `"Cn"`, and `"CN"` all resolve to China).
/// Returns `None` if `code` is not a known two-letter ASCII country code.
#[must_use]
pub fn lookup_country(code: &str) -> Option<CountryNames> {
    let bytes = code.as_bytes();
    if bytes.len() != 2 || !bytes[0].is_ascii_alphabetic() || !bytes[1].is_ascii_alphabetic() {
        return None;
    }

    let normalized = [bytes[0].to_ascii_uppercase(), bytes[1].to_ascii_uppercase()];
    ISO_COUNTRIES
        .binary_search_by_key(&normalized.as_slice(), |&(entry_code, _)| {
            entry_code.as_bytes()
        })
        .ok()
        .map(|idx| ISO_COUNTRIES[idx].1)
}

/// Looks up the English country name for an ISO 3166-1 alpha-2 code (case-insensitive).
#[must_use]
pub fn lookup_country_en(code: &str) -> Option<&'static str> {
    lookup_country(code).map(|names| names.en)
}

/// Looks up the Simplified Chinese country name for an ISO 3166-1 alpha-2 code (case-insensitive).
#[must_use]
pub fn lookup_country_zh(code: &str) -> Option<&'static str> {
    lookup_country(code).map(|names| names.zh)
}

// Sorted strictly ascending by two-letter uppercase ASCII code for binary search.
const ISO_COUNTRIES: &[(&str, CountryNames)] = &[
    ("AC", CountryNames::new("Ascension Island", "阿森松岛")),
    ("AD", CountryNames::new("Andorra", "安道尔")),
    (
        "AE",
        CountryNames::new("United Arab Emirates", "阿拉伯联合酋长国"),
    ),
    ("AF", CountryNames::new("Afghanistan", "阿富汗")),
    (
        "AG",
        CountryNames::new("Antigua and Barbuda", "安提瓜和巴布达"),
    ),
    ("AI", CountryNames::new("Anguilla", "安圭拉")),
    ("AL", CountryNames::new("Albania", "阿尔巴尼亚")),
    ("AM", CountryNames::new("Armenia", "亚美尼亚")),
    ("AO", CountryNames::new("Angola", "安哥拉")),
    ("AQ", CountryNames::new("Antarctica", "南极洲")),
    ("AR", CountryNames::new("Argentina", "阿根廷")),
    ("AS", CountryNames::new("American Samoa", "美属萨摩亚")),
    ("AT", CountryNames::new("Austria", "奥地利")),
    ("AU", CountryNames::new("Australia", "澳大利亚")),
    ("AW", CountryNames::new("Aruba", "阿鲁巴")),
    ("AX", CountryNames::new("Åland Islands", "奥兰群岛")),
    ("AZ", CountryNames::new("Azerbaijan", "阿塞拜疆")),
    (
        "BA",
        CountryNames::new("Bosnia and Herzegovina", "波斯尼亚和黑塞哥维那"),
    ),
    ("BB", CountryNames::new("Barbados", "巴巴多斯")),
    ("BD", CountryNames::new("Bangladesh", "孟加拉国")),
    ("BE", CountryNames::new("Belgium", "比利时")),
    ("BF", CountryNames::new("Burkina Faso", "布基纳法索")),
    ("BG", CountryNames::new("Bulgaria", "保加利亚")),
    ("BH", CountryNames::new("Bahrain", "巴林")),
    ("BI", CountryNames::new("Burundi", "布隆迪")),
    ("BJ", CountryNames::new("Benin", "贝宁")),
    ("BL", CountryNames::new("Saint Barthélemy", "圣巴泰勒米")),
    ("BM", CountryNames::new("Bermuda", "百慕大")),
    ("BN", CountryNames::new("Brunei", "文莱")),
    ("BO", CountryNames::new("Bolivia", "玻利维亚")),
    (
        "BQ",
        CountryNames::new("Caribbean Netherlands", "荷兰加勒比区"),
    ),
    ("BR", CountryNames::new("Brazil", "巴西")),
    ("BS", CountryNames::new("Bahamas", "巴哈马")),
    ("BT", CountryNames::new("Bhutan", "不丹")),
    ("BV", CountryNames::new("Bouvet Island", "布韦岛")),
    ("BW", CountryNames::new("Botswana", "博茨瓦纳")),
    ("BY", CountryNames::new("Belarus", "白俄罗斯")),
    ("BZ", CountryNames::new("Belize", "伯利兹")),
    ("CA", CountryNames::new("Canada", "加拿大")),
    (
        "CC",
        CountryNames::new("Cocos (Keeling) Islands", "科科斯（基林）群岛"),
    ),
    (
        "CD",
        CountryNames::new("Democratic Republic of the Congo", "刚果民主共和国"),
    ),
    (
        "CF",
        CountryNames::new("Central African Republic", "中非共和国"),
    ),
    (
        "CG",
        CountryNames::new("Republic of the Congo", "刚果共和国"),
    ),
    ("CH", CountryNames::new("Switzerland", "瑞士")),
    ("CI", CountryNames::new("Côte d'Ivoire", "科特迪瓦")),
    ("CK", CountryNames::new("Cook Islands", "库克群岛")),
    ("CL", CountryNames::new("Chile", "智利")),
    ("CM", CountryNames::new("Cameroon", "喀麦隆")),
    ("CN", CountryNames::new("China", "中国")),
    ("CO", CountryNames::new("Colombia", "哥伦比亚")),
    ("CP", CountryNames::new("Clipperton Island", "克利珀顿岛")),
    ("CR", CountryNames::new("Costa Rica", "哥斯达黎加")),
    ("CU", CountryNames::new("Cuba", "古巴")),
    ("CV", CountryNames::new("Cabo Verde", "佛得角")),
    ("CW", CountryNames::new("Curaçao", "库拉索")),
    ("CX", CountryNames::new("Christmas Island", "圣诞岛")),
    ("CY", CountryNames::new("Cyprus", "塞浦路斯")),
    ("CZ", CountryNames::new("Czechia", "捷克")),
    ("DE", CountryNames::new("Germany", "德国")),
    ("DG", CountryNames::new("Diego Garcia", "迪戈加西亚岛")),
    ("DJ", CountryNames::new("Djibouti", "吉布提")),
    ("DK", CountryNames::new("Denmark", "丹麦")),
    ("DM", CountryNames::new("Dominica", "多米尼克")),
    (
        "DO",
        CountryNames::new("Dominican Republic", "多米尼加共和国"),
    ),
    ("DZ", CountryNames::new("Algeria", "阿尔及利亚")),
    (
        "EA",
        CountryNames::new("Ceuta and Melilla", "休达和梅利利亚"),
    ),
    ("EC", CountryNames::new("Ecuador", "厄瓜多尔")),
    ("EE", CountryNames::new("Estonia", "爱沙尼亚")),
    ("EG", CountryNames::new("Egypt", "埃及")),
    ("EH", CountryNames::new("Western Sahara", "西撒哈拉")),
    ("ER", CountryNames::new("Eritrea", "厄立特里亚")),
    ("ES", CountryNames::new("Spain", "西班牙")),
    ("ET", CountryNames::new("Ethiopia", "埃塞俄比亚")),
    ("FI", CountryNames::new("Finland", "芬兰")),
    ("FJ", CountryNames::new("Fiji", "斐济")),
    ("FK", CountryNames::new("Falkland Islands", "福克兰群岛")),
    ("FM", CountryNames::new("Micronesia", "密克罗尼西亚联邦")),
    ("FO", CountryNames::new("Faroe Islands", "法罗群岛")),
    ("FR", CountryNames::new("France", "法国")),
    ("GA", CountryNames::new("Gabon", "加蓬")),
    ("GB", CountryNames::new("United Kingdom", "英国")),
    ("GD", CountryNames::new("Grenada", "格林纳达")),
    ("GE", CountryNames::new("Georgia", "格鲁吉亚")),
    ("GF", CountryNames::new("French Guiana", "法属圭亚那")),
    ("GG", CountryNames::new("Guernsey", "根西岛")),
    ("GH", CountryNames::new("Ghana", "加纳")),
    ("GI", CountryNames::new("Gibraltar", "直布罗陀")),
    ("GL", CountryNames::new("Greenland", "格陵兰")),
    ("GM", CountryNames::new("Gambia", "冈比亚")),
    ("GN", CountryNames::new("Guinea", "几内亚")),
    ("GP", CountryNames::new("Guadeloupe", "瓜德罗普")),
    ("GQ", CountryNames::new("Equatorial Guinea", "赤道几内亚")),
    ("GR", CountryNames::new("Greece", "希腊")),
    (
        "GS",
        CountryNames::new(
            "South Georgia and the South Sandwich Islands",
            "南乔治亚和南桑威奇群岛",
        ),
    ),
    ("GT", CountryNames::new("Guatemala", "危地马拉")),
    ("GU", CountryNames::new("Guam", "关岛")),
    ("GW", CountryNames::new("Guinea-Bissau", "几内亚比绍")),
    ("GY", CountryNames::new("Guyana", "圭亚那")),
    ("HK", CountryNames::new("Hong Kong", "中国香港")),
    (
        "HM",
        CountryNames::new("Heard Island and McDonald Islands", "赫德岛和麦克唐纳群岛"),
    ),
    ("HN", CountryNames::new("Honduras", "洪都拉斯")),
    ("HR", CountryNames::new("Croatia", "克罗地亚")),
    ("HT", CountryNames::new("Haiti", "海地")),
    ("HU", CountryNames::new("Hungary", "匈牙利")),
    ("IC", CountryNames::new("Canary Islands", "加那利群岛")),
    ("ID", CountryNames::new("Indonesia", "印度尼西亚")),
    ("IE", CountryNames::new("Ireland", "爱尔兰")),
    ("IL", CountryNames::new("Israel", "以色列")),
    ("IM", CountryNames::new("Isle of Man", "马恩岛")),
    ("IN", CountryNames::new("India", "印度")),
    (
        "IO",
        CountryNames::new("British Indian Ocean Territory", "英属印度洋领地"),
    ),
    ("IQ", CountryNames::new("Iraq", "伊拉克")),
    ("IR", CountryNames::new("Iran", "伊朗")),
    ("IS", CountryNames::new("Iceland", "冰岛")),
    ("IT", CountryNames::new("Italy", "意大利")),
    ("JE", CountryNames::new("Jersey", "泽西岛")),
    ("JM", CountryNames::new("Jamaica", "牙买加")),
    ("JO", CountryNames::new("Jordan", "约旦")),
    ("JP", CountryNames::new("Japan", "日本")),
    ("KE", CountryNames::new("Kenya", "肯尼亚")),
    ("KG", CountryNames::new("Kyrgyzstan", "吉尔吉斯斯坦")),
    ("KH", CountryNames::new("Cambodia", "柬埔寨")),
    ("KI", CountryNames::new("Kiribati", "基里巴斯")),
    ("KM", CountryNames::new("Comoros", "科摩罗")),
    (
        "KN",
        CountryNames::new("Saint Kitts and Nevis", "圣基茨和尼维斯"),
    ),
    ("KP", CountryNames::new("North Korea", "朝鲜")),
    ("KR", CountryNames::new("South Korea", "韩国")),
    ("KW", CountryNames::new("Kuwait", "科威特")),
    ("KY", CountryNames::new("Cayman Islands", "开曼群岛")),
    ("KZ", CountryNames::new("Kazakhstan", "哈萨克斯坦")),
    ("LA", CountryNames::new("Laos", "老挝")),
    ("LB", CountryNames::new("Lebanon", "黎巴嫩")),
    ("LC", CountryNames::new("Saint Lucia", "圣卢西亚")),
    ("LI", CountryNames::new("Liechtenstein", "列支敦士登")),
    ("LK", CountryNames::new("Sri Lanka", "斯里兰卡")),
    ("LR", CountryNames::new("Liberia", "利比里亚")),
    ("LS", CountryNames::new("Lesotho", "莱索托")),
    ("LT", CountryNames::new("Lithuania", "立陶宛")),
    ("LU", CountryNames::new("Luxembourg", "卢森堡")),
    ("LV", CountryNames::new("Latvia", "拉脱维亚")),
    ("LY", CountryNames::new("Libya", "利比亚")),
    ("MA", CountryNames::new("Morocco", "摩洛哥")),
    ("MC", CountryNames::new("Monaco", "摩纳哥")),
    ("MD", CountryNames::new("Moldova", "摩尔多瓦")),
    ("ME", CountryNames::new("Montenegro", "黑山")),
    ("MF", CountryNames::new("Saint Martin", "法属圣马丁")),
    ("MG", CountryNames::new("Madagascar", "马达加斯加")),
    ("MH", CountryNames::new("Marshall Islands", "马绍尔群岛")),
    ("MK", CountryNames::new("North Macedonia", "北马其顿")),
    ("ML", CountryNames::new("Mali", "马里")),
    ("MM", CountryNames::new("Myanmar", "缅甸")),
    ("MN", CountryNames::new("Mongolia", "蒙古")),
    ("MO", CountryNames::new("Macao", "中国澳门")),
    (
        "MP",
        CountryNames::new("Northern Mariana Islands", "北马里亚纳群岛"),
    ),
    ("MQ", CountryNames::new("Martinique", "马提尼克")),
    ("MR", CountryNames::new("Mauritania", "毛里塔尼亚")),
    ("MS", CountryNames::new("Montserrat", "蒙特塞拉特")),
    ("MT", CountryNames::new("Malta", "马耳他")),
    ("MU", CountryNames::new("Mauritius", "毛里求斯")),
    ("MV", CountryNames::new("Maldives", "马尔代夫")),
    ("MW", CountryNames::new("Malawi", "马拉维")),
    ("MX", CountryNames::new("Mexico", "墨西哥")),
    ("MY", CountryNames::new("Malaysia", "马来西亚")),
    ("MZ", CountryNames::new("Mozambique", "莫桑比克")),
    ("NA", CountryNames::new("Namibia", "纳米比亚")),
    ("NC", CountryNames::new("New Caledonia", "新喀里多尼亚")),
    ("NE", CountryNames::new("Niger", "尼日尔")),
    ("NF", CountryNames::new("Norfolk Island", "诺福克岛")),
    ("NG", CountryNames::new("Nigeria", "尼日利亚")),
    ("NI", CountryNames::new("Nicaragua", "尼加拉瓜")),
    ("NL", CountryNames::new("Netherlands", "荷兰")),
    ("NO", CountryNames::new("Norway", "挪威")),
    ("NP", CountryNames::new("Nepal", "尼泊尔")),
    ("NR", CountryNames::new("Nauru", "瑙鲁")),
    ("NU", CountryNames::new("Niue", "纽埃")),
    ("NZ", CountryNames::new("New Zealand", "新西兰")),
    ("OM", CountryNames::new("Oman", "阿曼")),
    ("PA", CountryNames::new("Panama", "巴拿马")),
    ("PE", CountryNames::new("Peru", "秘鲁")),
    (
        "PF",
        CountryNames::new("French Polynesia", "法属波利尼西亚"),
    ),
    (
        "PG",
        CountryNames::new("Papua New Guinea", "巴布亚新几内亚"),
    ),
    ("PH", CountryNames::new("Philippines", "菲律宾")),
    ("PK", CountryNames::new("Pakistan", "巴基斯坦")),
    ("PL", CountryNames::new("Poland", "波兰")),
    (
        "PM",
        CountryNames::new("Saint Pierre and Miquelon", "圣皮埃尔和密克隆"),
    ),
    ("PN", CountryNames::new("Pitcairn Islands", "皮特凯恩群岛")),
    ("PR", CountryNames::new("Puerto Rico", "波多黎各")),
    ("PS", CountryNames::new("Palestine", "巴勒斯坦")),
    ("PT", CountryNames::new("Portugal", "葡萄牙")),
    ("PW", CountryNames::new("Palau", "帕劳")),
    ("PY", CountryNames::new("Paraguay", "巴拉圭")),
    ("QA", CountryNames::new("Qatar", "卡塔尔")),
    ("RE", CountryNames::new("Réunion", "留尼汪")),
    ("RO", CountryNames::new("Romania", "罗马尼亚")),
    ("RS", CountryNames::new("Serbia", "塞尔维亚")),
    ("RU", CountryNames::new("Russia", "俄罗斯")),
    ("RW", CountryNames::new("Rwanda", "卢旺达")),
    ("SA", CountryNames::new("Saudi Arabia", "沙特阿拉伯")),
    ("SB", CountryNames::new("Solomon Islands", "所罗门群岛")),
    ("SC", CountryNames::new("Seychelles", "塞舌尔")),
    ("SD", CountryNames::new("Sudan", "苏丹")),
    ("SE", CountryNames::new("Sweden", "瑞典")),
    ("SG", CountryNames::new("Singapore", "新加坡")),
    (
        "SH",
        CountryNames::new("Saint Helena, Ascension and Tristan da Cunha", "圣赫勒拿"),
    ),
    ("SI", CountryNames::new("Slovenia", "斯洛文尼亚")),
    (
        "SJ",
        CountryNames::new("Svalbard and Jan Mayen", "斯瓦尔巴和扬马延"),
    ),
    ("SK", CountryNames::new("Slovakia", "斯洛伐克")),
    ("SL", CountryNames::new("Sierra Leone", "塞拉利昂")),
    ("SM", CountryNames::new("San Marino", "圣马力诺")),
    ("SN", CountryNames::new("Senegal", "塞内加尔")),
    ("SO", CountryNames::new("Somalia", "索马里")),
    ("SR", CountryNames::new("Suriname", "苏里南")),
    ("SS", CountryNames::new("South Sudan", "南苏丹")),
    (
        "ST",
        CountryNames::new("São Tomé and Príncipe", "圣多美和普林西比"),
    ),
    ("SV", CountryNames::new("El Salvador", "萨尔瓦多")),
    ("SX", CountryNames::new("Sint Maarten", "荷属圣马丁")),
    ("SY", CountryNames::new("Syria", "叙利亚")),
    ("SZ", CountryNames::new("Eswatini", "斯威士兰")),
    (
        "TA",
        CountryNames::new("Tristan da Cunha", "特里斯坦-达库尼亚"),
    ),
    (
        "TC",
        CountryNames::new("Turks and Caicos Islands", "特克斯和凯科斯群岛"),
    ),
    ("TD", CountryNames::new("Chad", "乍得")),
    (
        "TF",
        CountryNames::new("French Southern Territories", "法属南部领地"),
    ),
    ("TG", CountryNames::new("Togo", "多哥")),
    ("TH", CountryNames::new("Thailand", "泰国")),
    ("TJ", CountryNames::new("Tajikistan", "塔吉克斯坦")),
    ("TK", CountryNames::new("Tokelau", "托克劳")),
    ("TL", CountryNames::new("Timor-Leste", "东帝汶")),
    ("TM", CountryNames::new("Turkmenistan", "土库曼斯坦")),
    ("TN", CountryNames::new("Tunisia", "突尼斯")),
    ("TO", CountryNames::new("Tonga", "汤加")),
    ("TR", CountryNames::new("Turkey", "土耳其")),
    (
        "TT",
        CountryNames::new("Trinidad and Tobago", "特立尼达和多巴哥"),
    ),
    ("TV", CountryNames::new("Tuvalu", "图瓦卢")),
    ("TW", CountryNames::new("Taiwan", "中国台湾")),
    ("TZ", CountryNames::new("Tanzania", "坦桑尼亚")),
    ("UA", CountryNames::new("Ukraine", "乌克兰")),
    ("UG", CountryNames::new("Uganda", "乌干达")),
    (
        "UM",
        CountryNames::new("United States Minor Outlying Islands", "美国本土外小岛屿"),
    ),
    ("US", CountryNames::new("United States", "美国")),
    ("UY", CountryNames::new("Uruguay", "乌拉圭")),
    ("UZ", CountryNames::new("Uzbekistan", "乌兹别克斯坦")),
    ("VA", CountryNames::new("Vatican City", "梵蒂冈")),
    (
        "VC",
        CountryNames::new("Saint Vincent and the Grenadines", "圣文森特和格林纳丁斯"),
    ),
    ("VE", CountryNames::new("Venezuela", "委内瑞拉")),
    (
        "VG",
        CountryNames::new("British Virgin Islands", "英属维尔京群岛"),
    ),
    (
        "VI",
        CountryNames::new("U.S. Virgin Islands", "美属维尔京群岛"),
    ),
    ("VN", CountryNames::new("Vietnam", "越南")),
    ("VU", CountryNames::new("Vanuatu", "瓦努阿图")),
    (
        "WF",
        CountryNames::new("Wallis and Futuna", "瓦利斯和富图纳"),
    ),
    ("WS", CountryNames::new("Samoa", "萨摩亚")),
    ("XK", CountryNames::new("Kosovo", "科索沃")),
    ("YE", CountryNames::new("Yemen", "也门")),
    ("YT", CountryNames::new("Mayotte", "马约特")),
    ("ZA", CountryNames::new("South Africa", "南非")),
    ("ZM", CountryNames::new("Zambia", "赞比亚")),
    ("ZW", CountryNames::new("Zimbabwe", "津巴布韦")),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_is_strictly_sorted_and_well_formed() {
        assert_eq!(ISO_COUNTRIES.len(), 256);

        for window in ISO_COUNTRIES.windows(2) {
            let (prev_code, _) = window[0];
            let (curr_code, _) = window[1];
            assert!(
                prev_code < curr_code,
                "ISO_COUNTRIES must be strictly ascending: {prev_code:?} >= {curr_code:?}"
            );
        }

        for &(code, names) in ISO_COUNTRIES {
            assert_eq!(code.len(), 2, "invalid code length for {code:?}");
            assert!(
                code.bytes().all(|b| b.is_ascii_uppercase()),
                "code must be uppercase ASCII: {code:?}"
            );
            assert!(
                !names.en.trim().is_empty(),
                "empty English name for {code:?}"
            );
            assert!(
                !names.zh.trim().is_empty(),
                "empty Chinese name for {code:?}"
            );
            assert_eq!(lookup_country(code), Some(names));
            assert_eq!(lookup_country(&code.to_ascii_lowercase()), Some(names));
        }
    }

    #[test]
    fn case_insensitive_bilingual_lookup() {
        for code in ["CN", "cn", "Cn", "cN"] {
            let names = lookup_country(code).expect("CN must exist");
            assert_eq!(names.en, "China");
            assert_eq!(names.zh, "中国");
            assert_eq!(lookup_country_en(code), Some("China"));
            assert_eq!(lookup_country_zh(code), Some("中国"));
        }

        assert_eq!(lookup_country_en("us"), Some("United States"));
        assert_eq!(lookup_country_zh("Us"), Some("美国"));
        assert_eq!(lookup_country_en("gb"), Some("United Kingdom"));
        assert_eq!(lookup_country_zh("GB"), Some("英国"));
        assert_eq!(lookup_country_en("jp"), Some("Japan"));
        assert_eq!(lookup_country_zh("Jp"), Some("日本"));
        assert_eq!(lookup_country_en("aq"), Some("Antarctica"));
        assert_eq!(lookup_country_zh("AQ"), Some("南极洲"));
        assert_eq!(lookup_country_en("xk"), Some("Kosovo"));
        assert_eq!(lookup_country_zh("xk"), Some("科索沃"));
    }

    #[test]
    fn invalid_and_unknown_codes_return_none() {
        for invalid in [
            "", "C", "USA", "CN-SH", " CN", "CN ", "12", "C1", "ZZ", "XX", "中国",
        ] {
            assert_eq!(
                lookup_country(invalid),
                None,
                "expected None for {invalid:?}"
            );
            assert_eq!(lookup_country_en(invalid), None);
            assert_eq!(lookup_country_zh(invalid), None);
        }
    }
}
