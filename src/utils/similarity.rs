use std::collections::BTreeMap;

// Index Unicode scalar positions, as counted by strsim. Keep the common
// ASCII lookups in a direct table, even when only one input is ASCII.
pub(super) fn scorer(query: &str) -> impl Fn(&str) -> f64 + '_ {
    let len = query.chars().take(129).count();
    let mut ascii = [0_u128; 128];
    let mut other = BTreeMap::new();
    let mut chars = ['\0'; 128];
    if len <= 128 {
        for (i, ch) in query.chars().enumerate() {
            chars[i] = ch;
            let mask = if ch.is_ascii() {
                &mut ascii[ch as usize]
            } else {
                other.entry(ch).or_default()
            };
            *mask |= 1 << i;
        }
    }
    move |name| {
        if len == 0 || len > 128 {
            strsim::jaro_winkler(name, query)
        } else if len == query.len() && name.is_ascii() {
            score(name.bytes(), name.len(), query.as_bytes(), |b| {
                ascii[b as usize]
            })
        } else {
            score(name.chars(), name.chars().count(), &chars[..len], |ch| {
                if ch.is_ascii() {
                    ascii[ch as usize]
                } else {
                    other.get(&ch).copied().unwrap_or_default()
                }
            })
        }
    }
}

#[allow(clippy::suboptimal_flops)] // Fusing the prefix bonus would change rounding.
fn score<T: Copy + Eq + Default>(
    name: impl Iterator<Item = T> + Clone,
    name_len: usize,
    query: &[T],
    positions: impl Fn(T) -> u128,
) -> f64 {
    let radius = (name_len.max(query.len()) / 2).saturating_sub(1);
    let mut used = 0_u128;
    let mut name_matches = [T::default(); 128];
    let mut count = 0;

    // Like strsim, walk the name in order and take the first unused equal
    // character in the window. Stop when its left edge reaches query.len(),
    // so the shift is always below 128, even for arbitrarily long names.
    for (i, ch) in name.clone().take(query.len() + radius).enumerate() {
        let window = u128::MAX << i.saturating_sub(radius);
        let available = positions(ch) & !used & window;
        if available != 0 && available.trailing_zeros() as usize <= i + radius {
            // x & -x isolates the lowest set bit. Each match consumes one
            // distinct query position, so at most 128 characters are recorded.
            used |= available & available.wrapping_neg();
            name_matches[count] = ch;
            count += 1;
        }
    }
    if count == 0 {
        return 0.0;
    }

    // Compare the two matched subsequences in their original orders.
    let mut mismatches = 0;
    for &ch in &name_matches[..count] {
        mismatches += usize::from(ch != query[used.trailing_zeros() as usize]);
        used &= used - 1;
    }

    // Preserve strsim's integer division and floating-point operation order.
    let matches = count as f64;
    let jaro = (matches / name_len as f64
        + matches / query.len() as f64
        + (count - mismatches / 2) as f64 / matches)
        / 3.0;
    if jaro > 0.7 {
        let prefix = name
            .zip(query.iter().copied())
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
    fn unicode_positions_count_scalars() {
        // Shared UTF-8 bytes do not match. Combining marks are separate
        // positions, including those introduced by lowercasing.
        for (name, query) in [
            ("é", "ê"),
            ("請求書🦀abc", "求書請🦀abc"),
            ("a🦀é界xx", "a🦀é界xy"),
            ("e\u{301}.txt", "é.txt"),
            ("文🦀🦀a文", "🦀a文🦀文"),
        ] {
            compare(name, query);
            compare(query, name);
        }
        for len in [1, 63, 64, 65, 127, 128, 129] {
            let query = "界".repeat(len - 1) + "🦀";
            compare(&query, &query);
            compare(
                &("é".repeat(len + 254) + "🦀" + &"x".repeat(257 - len)),
                &query,
            );
        }
        compare(&"İ".repeat(64).to_lowercase(), &"i\u{307}".repeat(64));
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
