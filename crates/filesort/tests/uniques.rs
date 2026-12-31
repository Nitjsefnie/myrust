//! `Unique` against a set, in memory and with so many runs in its file that they are merged several times.

use filesort::*;
use session::Thd;
use std::collections::BTreeSet;

#[test]
fn each_value_comes_once_in_order() {
    let thd = &mut Thd::new(1);
    let mut seed = 5_u32;
    for (values, range, memory) in [
        (300, 1000, 1 << 20),
        (3000, 700, 4000),
        (6000, 60_000, 3200),
        (40_000, 100_000, 3200),
    ] {
        let mut unique = Unique::new(|a: &[u8], b: &[u8]| a.cmp(b), 6, memory);
        // `get`, then once more with `walk`.
        for round in 0..2 {
            let mut model = BTreeSet::new();
            for _ in 0..values {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
                let value = &u64::from((seed >> 8) % range).to_be_bytes()[2..];
                let is_new = unique.unique_add(thd, value).unwrap();
                assert!(is_new || model.contains(value));
                model.insert(value.to_vec());
            }
            assert_eq!(unique.is_in_memory(), memory > 100_000);
            let mut found: Vec<Vec<u8>> = Vec::new();
            if round == 1 {
                unique
                    .walk(thd, |_, value| {
                        found.push(value.to_vec());
                        Ok(())
                    })
                    .unwrap();
            } else {
                match unique.get(thd).unwrap().rows {
                    SortedResult::Positions(all) => found.extend(all.chunks(6).map(<[u8]>::to_vec)),
                    SortedResult::File(mut file) => {
                        let mut value = vec![0; 6];
                        while file.read(thd, &mut value).unwrap() {
                            found.push(value.clone());
                        }
                    }
                    rows => panic!("{rows:?}"),
                }
            }
            assert!(found.iter().eq(&model), "{} {}", found.len(), model.len());
            unique.reset();
        }
    }
}

/// `Unique::get_use_cost`, against the C++ function with these constants of the cost model and 256 KiB of memory.
#[test]
fn costs_are_those_of_mysql() {
    let costs = UniqueCosts {
        key_compare_cost: 0.05,
        io_block_read_cost: 1.0,
        disk_seek_base_cost: 0.9,
    };
    for (nkeys, key_size, expected) in [
        (0, 6, 0.0),
        (0, 30, 0.0),
        (1, 6, 0.09403579829582327),
        (1, 30, 0.09403579829582327),
        (8000, 6, 9220.548855500421),
        (8000, 30, 6552.319637573164),
        (9000, 6, 5903.275808450945),
        (9000, 30, 7819.8086826039835),
        (100000, 6, 77469.9443083051),
        (100000, 30, 81066.11633016344),
        (1000000, 6, 940687.0090140017),
        (1000000, 30, 985167.1722079267),
        (5000000, 6, 5265253.080630039),
        (5000000, 30, 5568423.119906399),
    ] {
        let cost = costs.get_use_cost(nkeys, key_size, 262_144);
        assert!(
            (cost - expected).abs() <= expected * 1e-14,
            "{nkeys} {key_size}: {cost} {expected}"
        );
    }
}
