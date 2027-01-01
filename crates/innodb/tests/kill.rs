//! A process killed at a random moment while its threads change trees, then recovery: every thread's trees must be those
//! after one of its steps, and not before the last one that it knew to be on the disk.

mod common;

use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use common::engine::*;
use common::pages::random;
use common::tree::*;
use innodb::btr0btr::*;
use innodb::dict0mem::*;
use innodb::fil0fil::*;
use innodb::log0log::*;
use innodb::mtr0mtr::*;

const THREADS: usize = 4;
const STEPS: usize = 4000;
const FLAGS_DYNAMIC: u32 = DICT_TF_COMPACT | 1 << DICT_TF_POS_ATOMIC_BLOBS;

fn models(all: Model) -> Vec<Model> {
    let mut m = vec![Model::new(); THREADS];
    all.into_iter().for_each(|(k, v)| {
        m[k[0] as usize].insert(k, v);
    });
    m
}

/// The process that is killed
fn child(dir: &TestDir, seed: u64, roots: (u32, u32)) {
    let _srv = dir.start();
    fil_ibd_open(SPACE, "t/btree", "./t/btree.ibd").unwrap();
    let t = &table(FLAGS_DYNAMIC, roots.0, roots.1);
    let whole = |(k, v): (_, (u32, Option<usize>))| (k, (v.0, v.1.unwrap()));
    let model = Trees::read(t).clust.into_iter().map(whole).collect();
    std::thread::scope(|s| {
        for (n, mut m) in models(model).into_iter().enumerate() {
            let sure = std::fs::File::create(dir.path.join(format!("sure{n}"))).unwrap();
            s.spawn(move || {
                let mut done = 0u64;
                plan(n as u8, seed + n as u64, STEPS, &mut m, |op| {
                    apply(t, &op);
                    done += 1;
                    if done % 37 == n as u64 {
                        log_sys().flush_to_disk();
                        sure.write_all_at(&done.to_le_bytes(), 0).unwrap();
                    }
                })
            });
        }
    });
}

/// Finds the step after which the trees of thread `n` were as they are. Returns the model then and the keys whose
/// external values are not whole; how far it went is added to `at`.
fn replay(n: usize, seed: u64, sure: u64, before: &Model, got: &Trees, at: &mut u64) -> (Model, Vec<Vec<u8>>) {
    let mut ops = Vec::new();
    plan(n as u8, seed, STEPS, &mut before.clone(), |op| ops.push(op));
    let mut now = Trees::of(before);
    let mine = |k: &[u8]| k[0] as usize == n;
    let partial: Vec<_> = got
        .clust
        .iter()
        .filter(|(k, v)| mine(k) && v.1.is_none())
        .map(|(k, _)| k.clone())
        .collect();
    let mut all: std::collections::BTreeSet<_> = now.clust.keys().cloned().collect();
    all.extend(got.clust.keys().filter(|k| mine(k)).cloned());
    all.extend(got.sec.iter().filter(|(k, _)| mine(k)).map(|(k, _)| k.clone()));
    let differs = |now: &Trees, k: &Vec<u8>| {
        let sec = |t: &Trees| {
            t.sec
                .range((k.clone(), 0)..=(k.clone(), u32::MAX))
                .map(|x| x.1)
                .collect::<Vec<_>>()
        };
        let whole = match (now.clust.get(k), got.clust.get(k)) {
            (Some(a), Some(b)) => a.0 == b.0 && (a.1 == b.1 || b.1.is_none()),
            (a, b) => a.is_none() && b.is_none(),
        };
        !whole || sec(now) != sec(got)
    };
    let mut wrong = all.iter().filter(|k| differs(&now, k)).count();
    for i in 0..=ops.len() {
        // What is not whole belongs to the last step or to the one that had begun.
        let key = |i: usize| match ops.get(i)? {
            Op::InsertClust(k, ..) | Op::UpdateClust(k, ..) | Op::DeleteClust(k, _) => Some(k),
            _ => None,
        };
        let near = [key(i), i.checked_sub(1).and_then(key)];
        if wrong == 0 && i as u64 >= sure && partial.iter().all(|k| near.contains(&Some(k))) {
            *at += i as u64;
            let model = now.clust.into_iter().map(|(k, v)| (k, (v.0, v.1.unwrap()))).collect();
            return (model, partial);
        }
        let Some(op) = ops.get(i) else { break };
        let (Op::InsertClust(k, a, _)
        | Op::UpdateClust(k, a, _)
        | Op::DeleteClust(k, a)
        | Op::InsertSec(k, a)
        | Op::DeleteSec(k, a)) = op;
        wrong -= differs(&now, k) as usize;
        match op {
            Op::InsertClust(_, _, len) | Op::UpdateClust(_, _, len) => {
                now.clust.insert(k.clone(), (*a, Some(*len)));
            }
            Op::DeleteClust(..) => {
                now.clust.remove(k);
            }
            Op::InsertSec(..) => {
                now.sec.insert((k.clone(), *a));
            }
            Op::DeleteSec(..) => {
                now.sec.remove(&(k.clone(), *a));
            }
        }
        wrong += differs(&now, k) as usize;
    }
    panic!("thread {n}: the trees are those after no step from {sure} on; not whole: {partial:?}")
}

#[test]
fn killed_at_random() {
    let env = |name: &str| std::env::var(name).ok();
    let page_size = env("INNODB_TEST_PAGE_SIZE").map_or(4096, |v| v.parse().unwrap());
    if let Some(args) = env("INNODB_TEST_CHILD") {
        let num: Vec<u64> = args.split(' ').skip(1).map(|n| n.parse().unwrap()).collect();
        let dir = TestDir::existing(PathBuf::from(args.split(' ').next().unwrap()), page_size);
        return child(&dir, num[0], (num[1] as u32, num[2] as u32));
    }
    let mut seed = env("INNODB_TEST_SEED").map_or(1, |v| v.parse().unwrap());
    let rounds = env("INNODB_TEST_ROUNDS").map_or(4, |v| v.parse().unwrap());
    let dir = TestDir::new("kill", page_size);
    let srv = dir.start();
    create_space(SPACE, "./t/btree.ibd");
    let mut mtr = mtr_t::start();
    let root = btr_create(&mut mtr, DICT_CLUSTERED | DICT_UNIQUE, SPACE, 11, true, None).unwrap();
    let sec = btr_create(&mut mtr, 0, SPACE, 12, true, None).unwrap();
    drop(mtr);
    srv.shutdown().unwrap();
    let mut before = vec![Model::new(); THREADS];
    for round in 0..rounds {
        let work = 1000 * (random(&mut seed) as u64 % 1_000_000) + 1;
        let mut c = Command::new(std::env::current_exe().unwrap())
            .env(
                "INNODB_TEST_CHILD",
                format!("{} {work} {root} {sec}", dir.path.display()),
            )
            .env("INNODB_TEST_PAGE_SIZE", page_size.to_string())
            .args(["killed_at_random", "--exact", "--nocapture"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(60 + random(&mut seed) as u64 % 900));
        c.kill().unwrap();
        let ended = c.wait().unwrap().code();
        assert!(matches!(ended, None | Some(0)), "the process failed by itself");
        let sure = |n| {
            let b = std::fs::read(dir.path.join(format!("sure{n}"))).unwrap_or_default();
            let _ = std::fs::remove_file(dir.path.join(format!("sure{n}")));
            b.try_into().map_or(0, u64::from_le_bytes)
        };
        let srv = dir.start();
        fil_ibd_open(SPACE, "t/btree", "./t/btree.ibd").unwrap();
        let t = table(FLAGS_DYNAMIC, root, sec);
        validate(&t);
        let got = Trees::read(&t);
        let (mut at, mut not_whole) = (0, 0);
        for (n, m) in before.iter_mut().enumerate() {
            let partial;
            (*m, partial) = replay(n, work + n as u64, sure(n), m, &got, &mut at);
            not_whole += partial.len();
            for k in partial {
                apply(&t, &Op::DeleteClust(k.clone(), 0));
                if got.sec.contains(&(k.clone(), m[&k].0)) {
                    apply(&t, &Op::DeleteSec(k.clone(), m[&k].0));
                }
                m.remove(&k);
            }
        }
        eprintln!(
            "round {round}: {at} steps, {not_whole} values not whole, {} redo records on {} pages",
            srv.recovery.n_records, srv.recovery.n_pages
        );
        let all: Model = before.iter().flatten().map(|(k, v)| (k.clone(), *v)).collect();
        // A step pair may be torn: the row is in one index only.
        validate(&t);
        assert!(Trees::read(&t).clust == Trees::of(&all).clust);
        for (k, (a, _)) in &all {
            if !got.sec.contains(&(k.clone(), *a)) {
                apply(&t, &Op::InsertSec(k.clone(), *a));
            }
        }
        for (k, a) in got.sec.iter().filter(|(k, a)| all.get(k).is_none_or(|v| v.0 != *a)) {
            if Trees::read(&t).sec.contains(&(k.clone(), *a)) {
                apply(&t, &Op::DeleteSec(k.clone(), *a));
            }
        }
        check(&t, &all);
        if round % 3 == 0 {
            log_sys().flush_to_disk();
            srv.crash();
        } else {
            srv.shutdown().unwrap();
        }
    }
}
