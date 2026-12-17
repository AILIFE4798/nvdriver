//! Data-only GM200 checks. The loader itself remains GV100-only until every
//! GM200 load and teardown path has a chip-gated selector.
extern crate std;

use super::{clock_gating_gm200_tables as tables, clock_gating_tables::Table};
use std::vec::Vec;

struct Profile {
    blcg: &'static [Table<(u32, u32)>],
    slcg: &'static [Table<(u32, u32, u32)>],
    engine_descriptors: &'static [(u32, u32)],
}

const GM200_PROFILE: Profile = Profile {
    blcg: tables::BLCG,
    slcg: tables::SLCG,
    engine_descriptors: tables::ENGINE_DESCRIPTORS,
};

#[test]
fn gm200_tables_match_the_pinned_stock_loader_data() {
    let mut table_indexes = [0usize; 3];
    let mut entries = 0usize;
    let mut loader_cases = 0usize;

    for line in include_str!("clock_gating_gm200_vectors.txt").lines() {
        if line.is_empty() || line.starts_with("//") {
            continue;
        }
        let fields: Vec<_> = line.split(';').collect();
        if fields[0] != "T" {
            assert_eq!(fields.len(), 4, "malformed GM200 loader vector: {line}");
            loader_cases += 1;
            continue;
        }
        let [_, kind, table, words] = fields.as_slice() else {
            panic!("malformed GM200 table vector: {line}");
        };
        let words: Vec<u32> = words
            .split_whitespace()
            .map(|word| u32::from_str_radix(word, 16).unwrap())
            .collect();
        let index = match *kind {
            "B" => {
                let (ident, rows) = GM200_PROFILE.blcg[table_indexes[0]];
                let actual: Vec<_> = rows.iter().flat_map(|row| [row.0, row.1]).collect();
                assert_eq!(
                    (ident, actual),
                    (u32::from_str_radix(table, 16).unwrap(), words)
                );
                entries += rows.len();
                0
            }
            "S" => {
                let (ident, rows) = GM200_PROFILE.slcg[table_indexes[1]];
                let actual: Vec<_> = rows.iter().flat_map(|row| [row.0, row.1, row.2]).collect();
                assert_eq!(
                    (ident, actual),
                    (u32::from_str_radix(table, 16).unwrap(), words)
                );
                entries += rows.len();
                1
            }
            "E" => {
                let (ident, descriptor) = GM200_PROFILE.engine_descriptors[table_indexes[2]];
                assert_eq!(
                    [ident, descriptor],
                    [u32::from_str_radix(table, 16).unwrap(), words[0],]
                );
                2
            }
            _ => panic!("malformed GM200 table vector: {line}"),
        };
        table_indexes[index] += 1;
    }

    assert_eq!(table_indexes, [19, 23, 18]);
    assert_eq!(entries, 198);
    assert_eq!(loader_cases, 6_562);
}
