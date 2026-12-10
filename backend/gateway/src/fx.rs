use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, RwLock};

use broker::{QuoteRate, QuoteRateOf};

use crate::feed::FeedInstrument;
use crate::instruments::Catalog;

const ACCOUNT_CURRENCY: &str = "USD";
const MAX_HOPS: usize = 3;

const KNOWN_FX_QUOTES: &[&str] = &[
    "USD", "EUR", "GBP", "JPY", "CHF", "CAD", "AUD", "NZD", "HUF", "CZK", "DKK", "HKD", "NOK",
    "SEK", "PLN", "MXN", "TRY", "ZAR", "SGD", "CNH", "CNY",
];

pub fn forex_currencies(f: &FeedInstrument) -> Option<(String, String)> {
    let is_forex_cat = f.category.eq_ignore_ascii_case("forex");
    let is_unknown_cat = f.category.is_empty() || f.category.eq_ignore_ascii_case("other");
    if !is_forex_cat && !is_unknown_cat {
        return None;
    }
    let raw = if !f.canonical.is_empty() {
        f.canonical.as_str()
    } else {
        f.symbol.as_str()
    };
    let clean: String = raw
        .chars()
        .filter(|c| *c != '/' && *c != '-' && *c != '_' && !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    if clean.len() == 6 && clean.bytes().all(|b| b.is_ascii_uppercase()) {
        let base = &clean[0..3];
        let quote = &clean[3..6];
        if is_forex_cat || (KNOWN_FX_QUOTES.contains(&base) && KNOWN_FX_QUOTES.contains(&quote)) {
            return Some((base.to_string(), quote.to_string()));
        }
    }
    None
}

fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

fn mul_ratio(n1: u128, d1: u128, n2: u128, d2: u128) -> Option<(u128, u128)> {
    let g1 = gcd_u128(n1, d2);
    let g2 = gcd_u128(n2, d1);
    let num = (n1 / g1).checked_mul(n2 / g2)?;
    let den = (d1 / g2).checked_mul(d2 / g1)?;
    let g = gcd_u128(num, den);
    if g == 0 {
        return None;
    }
    Some((num / g, den / g))
}

pub fn quote_to_usd(
    catalog: &Catalog,
    id: u32,
    override_price: Option<i64>,
    marks: &HashMap<u32, i64>,
) -> Option<QuoteRate> {
    let Some(target) = catalog.get(id) else {
        return Some(QuoteRate::ONE);
    };
    let Some((_base, quote)) = forex_currencies(target) else {
        return Some(QuoteRate::ONE);
    };
    if quote == ACCOUNT_CURRENCY {
        return Some(QuoteRate::ONE);
    }

    let mut pairs: Vec<&FeedInstrument> = catalog.by_id.values().collect();
    pairs.sort_by_key(|f| f.id);

    let mut adj: HashMap<String, Vec<(String, u128, u128)>> = HashMap::new();
    for inst in pairs {
        let Some((b, q)) = forex_currencies(inst) else {
            continue;
        };
        let price = if inst.id == id {
            override_price.or_else(|| marks.get(&inst.id).copied())
        } else {
            marks.get(&inst.id).copied()
        };
        let Some(p) = price.filter(|&p| p > 0) else {
            continue;
        };
        let Some(scale) = 10u128.checked_pow(u32::from(inst.price_decimals)) else {
            continue;
        };
        let p_u = p as u128;
        adj.entry(b.clone())
            .or_default()
            .push((q.clone(), p_u, scale));
        adj.entry(q).or_default().push((b, scale, p_u));
    }

    let mut visited: HashSet<String> = HashSet::new();
    visited.insert(quote.clone());
    let mut queue: VecDeque<(String, u128, u128, usize)> = VecDeque::new();
    queue.push_back((quote, 1, 1, 0));

    while let Some((curr, num, den, depth)) = queue.pop_front() {
        if depth >= MAX_HOPS {
            continue;
        }
        let Some(edges) = adj.get(&curr) else {
            continue;
        };
        for (next, en, ed) in edges {
            let Some((nn, nd)) = mul_ratio(num, den, *en, *ed) else {
                continue;
            };
            if next == ACCOUNT_CURRENCY {
                return QuoteRate::from_ratio_u128(nn, nd);
            }
            if visited.insert(next.clone()) {
                queue.push_back((next.clone(), nn, nd, depth + 1));
            }
        }
    }

    None
}

pub fn quote_rate_fn(catalog: Arc<RwLock<Catalog>>) -> QuoteRateOf {
    Arc::new(move |id, override_price, marks| {
        let cat = catalog.read().unwrap_or_else(|e| e.into_inner());
        quote_to_usd(&cat, id, override_price, marks)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::feed::Source;
    use crate::instruments::Mode;

    fn inst(id: u32, symbol: &str, category: &str, pd: u8) -> FeedInstrument {
        FeedInstrument {
            id,
            symbol: symbol.to_string(),
            canonical: symbol.to_string(),
            category: category.to_string(),
            price_decimals: pd,
            qty_decimals: 0,
            source: Source::V2,
            ..Default::default()
        }
    }

    fn test_catalog() -> Catalog {
        let items = vec![
            inst(1, "BTC-USDT", "crypto", 2),
            inst(2, "XAUUSD", "metals", 2),
            inst(3, "AAPL", "stocks", 2),
            inst(10, "EURUSD", "forex", 5),
            inst(11, "GBPUSD", "forex", 5),
            inst(12, "USDJPY", "forex", 3),
            inst(13, "USDCHF", "forex", 5),
            inst(14, "EURGBP", "forex", 5),
            inst(15, "EURJPY", "forex", 3),
            inst(16, "EURHUF", "forex", 3),
            inst(17, "CHFNOK", "forex", 5),
        ];
        Catalog {
            platform: items.iter().map(|f| (f.id, Mode::Trade)).collect(),
            by_id: items.into_iter().map(|f| (f.id, f)).collect(),
            source: "test",
            version: None,
            updated_at: None,
        }
    }

    #[test]
    fn non_forex_and_usd_quoted_forex_return_one() {
        let cat = test_catalog();
        let empty = HashMap::new();
        for id in [1, 2, 3, 10, 11] {
            assert_eq!(quote_to_usd(&cat, id, None, &empty), Some(QuoteRate::ONE));
        }
    }

    #[test]
    fn direct_inverse_usdjpy_gives_exact_1000_over_price() {
        let cat = test_catalog();
        let marks = HashMap::from([(12, 161_192)]);
        let r = quote_to_usd(&cat, 12, Some(161_192), &marks).unwrap();
        assert_eq!(
            broker::margin_for_at(161_192, 1000, 3, 0, 50, 100, r),
            2_000,
            "0.01 лот USD/JPY при 1:50 = ровно $20.00"
        );
    }

    #[test]
    fn one_hop_crosses_use_direct_usd_leg() {
        let cat = test_catalog();
        let marks = HashMap::from([
            (11, 127_500), // GBPUSD = 1.27500
            (12, 150_000), // USDJPY = 150.000
            (14, 85_000),  // EURGBP = 0.85000
            (15, 162_000), // EURJPY = 162.000
        ]);
        // EURGBP quote=GBP -> GBPUSD = 1.27500 = 51/40
        let r_gbp = quote_to_usd(&cat, 14, Some(85_000), &marks).unwrap();
        assert_eq!(r_gbp, QuoteRate::new(51, 40).unwrap());

        // EURJPY quote=JPY -> 1/USDJPY = 1/150
        let r_jpy = quote_to_usd(&cat, 15, Some(162_000), &marks).unwrap();
        assert_eq!(r_jpy, QuoteRate::new(1, 150).unwrap());
    }

    #[test]
    fn two_hop_crosses_eurhuf_and_chfnok_resolve_cleanly() {
        let cat = test_catalog();
        let marks = HashMap::from([
            (10, 108_566),   // EURUSD = 1.08566
            (13, 88_000),    // USDCHF = 0.88000
            (16, 398_500),   // EURHUF = 398.500
            (17, 1_250_000), // CHFNOK = 12.50000
        ]);
        // EURHUF: 1000 EUR at 398.500 HUF/EUR => notional = 1000 * 1.08566 = $1085.66; margin @1:50 = $21.71
        let r_huf = quote_to_usd(&cat, 16, Some(398_500), &marks).unwrap();
        assert_eq!(
            broker::margin_for_at(398_500, 1000, 3, 0, 50, 100, r_huf),
            2_171
        );

        // CHFNOK: 1000 CHF at 12.50000 NOK/CHF => 1000 CHF / 0.88 = $1136.3636...; margin @1:50 = $22.72
        let r_nok = quote_to_usd(&cat, 17, Some(1_250_000), &marks).unwrap();
        assert_eq!(
            broker::margin_for_at(1_250_000, 1000, 5, 0, 50, 100, r_nok),
            2_272
        );
    }

    #[test]
    fn missing_conversion_leg_fails_closed() {
        let cat = test_catalog();
        let marks = HashMap::from([(16, 398_500)]); // EURUSD missing
        assert_eq!(quote_to_usd(&cat, 16, Some(398_500), &marks), None);
    }
}
