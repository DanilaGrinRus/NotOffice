//! Pair kerning from the `kern` table.

use skrifa::raw::TableProvider as _;

/// Glyph pairs in ascending order with their adjustment in font units.
#[derive(Default)]
pub(crate) struct Pairs(Vec<(u32, i16)>);

fn key(first: u16, second: u16) -> u32 {
    u32::from(first) << 16 | u32::from(second)
}

impl Pairs {
    pub(crate) fn read(font: &skrifa::FontRef<'_>) -> Self {
        let table = font.data_for_tag(skrifa::Tag::new(b"kern"));
        Self(table.map_or_else(Vec::new, |table| parse(table.as_bytes())))
    }

    pub(crate) fn get(&self, first: u16, second: u16) -> f32 {
        self.0
            .binary_search_by_key(&key(first, second), |pair| pair.0)
            .map_or(0.0, |index| f32::from(self.0[index].1))
    }
}

fn parse(table: &[u8]) -> Vec<(u32, i16)> {
    let word = |at: usize| {
        let bytes = table.get(at..at.checked_add(2)?)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    };
    let mut pairs = Vec::new();
    // Apple's table starts with version 1 and is laid out differently.
    if word(0) != Some(0) {
        return pairs;
    }
    let mut start = 4;
    for _ in 0..word(2).unwrap_or(0) {
        let header = (word(start + 2), word(start + 4), word(start + 6));
        let (Some(length), Some(coverage), Some(count)) = header else {
            break;
        };
        // Format 0, horizontal, neither minimum values nor cross-stream.
        if coverage & 0xff07 == 1 {
            for index in 0..usize::from(count) {
                let at = start + 14 + index * 6;
                let (Some(first), Some(second), Some(value)) =
                    (word(at), word(at + 2), word(at + 4))
                else {
                    break;
                };
                pairs.push((key(first, second), value as i16));
            }
        }
        start += usize::from(length).max(6);
    }
    // The first subtable that has a pair decides.
    pairs.sort_by_key(|pair| pair.0);
    pairs.dedup_by_key(|pair| pair.0);
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairs_are_found_and_broken_tables_are_harmless() {
        let words: [u16; 15] = [0, 1, 0, 26, 1, 2, 0, 0, 0, 3, 5, 0xffce, 3, 9, 40];
        let table: Vec<u8> = words.iter().flat_map(|word| word.to_be_bytes()).collect();
        let pairs = Pairs(parse(&table));
        assert_eq!((pairs.get(3, 5), pairs.get(3, 9)), (-50.0, 40.0));
        assert_eq!((pairs.get(5, 3), pairs.get(0, 0)), (0.0, 0.0));
        for length in 0..table.len() {
            assert!(parse(&table[..length]).len() < 2);
        }
        let mut endless = table.clone();
        endless[2..4].fill(0xff);
        endless[6..8].fill(0);
        parse(&endless);
    }
}
