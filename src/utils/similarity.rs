// Each bit marks one position in the lowercased query. Reuse this index for
// the entire sort, including when every filename is different.
pub(super) fn scorer(query: &str) -> impl Fn(&str) -> f64 + '_ {
    let positions = (!query.is_empty() && query.len() <= 128 && query.is_ascii()).then(|| {
        let mut positions = [0_u128; 128];
        for (i, byte) in query.bytes().enumerate() {
            positions[byte as usize] |= 1 << i;
        }
        positions
    });
    move |name| match &positions {
        Some(index) if name.is_ascii() => ascii_score(name.as_bytes(), query.as_bytes(), index),
        _ => strsim::jaro_winkler(name, query),
    }
}

#[allow(clippy::suboptimal_flops)] // Fusing the prefix bonus would change rounding.
fn ascii_score(name: &[u8], query: &[u8], positions: &[u128; 128]) -> f64 {
    let radius = (name.len().max(query.len()) / 2).saturating_sub(1);
    let mut used = 0_u128;
    let mut name_matches = [0_u8; 128];
    let mut count = 0;

    // Like strsim, walk the name in order and take the first unused equal
    // character in the window. Stop when its left edge reaches query.len(),
    // so the shift is always below 128, even for arbitrarily long names.
    for (i, &byte) in name.iter().take(query.len() + radius).enumerate() {
        let window = u128::MAX << i.saturating_sub(radius);
        let available = positions[byte as usize] & !used & window;
        if available != 0 && available.trailing_zeros() as usize <= i + radius {
            // x & -x isolates the lowest set bit. Each match consumes one
            // distinct query position, so at most 128 bytes are recorded.
            used |= available & available.wrapping_neg();
            name_matches[count] = byte;
            count += 1;
        }
    }
    if count == 0 {
        return 0.0;
    }

    // Compare the two matched subsequences in their original orders.
    let mut mismatches = 0;
    for &byte in &name_matches[..count] {
        mismatches += usize::from(byte != query[used.trailing_zeros() as usize]);
        used &= used - 1;
    }

    // Preserve strsim's integer division and floating-point operation order.
    let matches = count as f64;
    let jaro = (matches / name.len() as f64
        + matches / query.len() as f64
        + (count - mismatches / 2) as f64 / matches)
        / 3.0;
    if jaro > 0.7 {
        let prefix = name
            .iter()
            .zip(query)
            .take(4)
            .take_while(|(a, b)| a == b)
            .count();
        jaro + 0.1 * prefix as f64 * (1.0 - jaro)
    } else {
        jaro
    }
}

#[cfg(test)]
mod tests {
    use super::scorer;

    fn compare(name: &str, query: &str) {
        assert_eq!(
            scorer(query)(name).to_bits(),
            strsim::jaro_winkler(name, query).to_bits(),
            "name {name:?}, query {query:?}"
        );
    }

    #[test]
    fn exhaustive_short_scores() {
        // Each leading one is a sentinel. The remaining bits enumerate all
        // binary strings of lengths zero through six, including duplicates.
        let words: Vec<_> = (1..128).map(|i| format!("{i:b}")[1..].to_owned()).collect();
        for query in &words {
            for name in &words {
                compare(name, query);
            }
        }
    }

    #[test]
    fn window_edges_and_fallbacks() {
        for len in [1, 63, 64, 65, 127, 128, 129] {
            let query = "a".repeat(len - 1) + "b";
            compare(&query, &query);
            // A 512-byte name gives radius 255. Place the only possible
            // match just inside, on, and just outside the last window.
            for i in len + 253..=len + 255 {
                let name = "x".repeat(i) + "b" + &"x".repeat(511 - i);
                compare(&name, &query);
            }
        }
        // Radius three. The first 'b' can be too early or already used.
        for query in ["bxxxxxxb", "bxxxxbxx", "xxxxxxxb"] {
            for name in ["xxxxbxxx", "bxxxbxxx", "xxxbxxxx"] {
                compare(name, query);
                compare(query, name);
            }
        }
        compare("文件.rs", "file.rs");
        compare("cafe", "café");
    }

    #[test]
    fn transpositions_and_prefix_bonus() {
        // Three mismatched positions count as one transposition.
        compare("abcdef", "bcadef");
        // Common prefixes just below, at and above the four-byte cap.
        for query in ["abcxefgh", "abcdxfgh", "abcdexgh"] {
            compare("abcdefgh", query);
        }

        // Both Jaro scores are mathematically 0.7. With strsim's rounding
        // they land one representable value to either side of the cutoff.
        let cutoff = 0.7_f64.to_bits();
        for (name, query, bits) in [
            ("abcdefghij", "abcdfehgjixxxxxxxxxxxxxxx", cutoff - 1),
            ("abcxy", "abczzz", cutoff + 1),
        ] {
            assert_eq!(strsim::jaro(name, query).to_bits(), bits);
            compare(name, query);
        }
    }

    #[test]
    fn varied_ascii_scores() {
        let mut seed = 42_u32;
        let mut generate = |len, alphabet| -> String {
            (0..len)
                .map(|_| {
                    seed ^= seed << 13;
                    seed ^= seed >> 17;
                    seed ^= seed << 5;
                    char::from(seed as u8 % alphabet)
                })
                .collect()
        };
        for len in 1..=128 {
            for alphabet in [2, 7, 128] {
                let query = generate(len, alphabet);
                for size in [len / 2, len, len * 2 + 1] {
                    compare(&generate(size, alphabet), &query);
                }
            }
        }
    }
}
