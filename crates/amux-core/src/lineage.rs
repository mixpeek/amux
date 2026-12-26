//! Where a thing came from and where it is used (VISION.md A19).
//!
//! A link says that `child` was made from `parent`, or holds it. Following links up answers "where did this
//! come from", and down "where is it used". Both stop at anything the asker may not open: they learn that
//! the trail goes on, and nothing of what it goes to. What lies behind it is not shown either, even if they
//! could open that, since how two things are joined is known only to those who may see what joins them.
//!
//! Pure: the store finds links and `access::authorize` says who may open what.

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum How {
    /// Read in from it: a table from a spreadsheet.
    Imported,
    /// Another version to work on.
    Forked,
    /// Shown or named inside it: a clip in a repair.
    Holds,
}

impl How {
    pub const ALL: [How; 3] = [How::Imported, How::Forked, How::Holds];
    pub fn as_str(self) -> &'static str {
        match self {
            How::Imported => "imported",
            How::Forked => "forked",
            How::Holds => "holds",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Link {
    pub child: String,
    pub parent: String,
    pub how: How,
    pub at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Way {
    /// To what it came from.
    Up,
    /// To where it is used.
    Down,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub id: String,
    /// How many links away. The thing asked about is 0 and not listed.
    pub far: u32,
    /// The thing one link nearer, and how the two are joined.
    pub from: String,
    pub how: How,
    pub at: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Trail {
    /// Nearest first.
    pub steps: Vec<Step>,
    /// Something here joins to what the asker may not open.
    pub hidden: bool,
    /// There is more than was looked at.
    pub cut: bool,
}

/// Follow the links from `start`. `links` gives those that touch any of these in that direction, and is asked
/// once for each link of distance, so ten links away costs ten questions however wide the trail is.
pub fn follow<E>(start: &str, way: Way, most: usize, farthest: u32, mut links: impl FnMut(&[String]) -> Result<Vec<Link>, E>, mut may_open: impl FnMut(&str) -> bool) -> Result<Trail, E> {
    let mut trail = Trail::default();
    let mut seen: BTreeSet<String> = [start.to_string()].into();
    let mut edge = vec![start.to_string()];
    for far in 1..=farthest + 1 {
        let found = links(&edge)?;
        // One step for each new thing, by its earliest link, so the answer is the same every time.
        let mut next: BTreeMap<String, Link> = BTreeMap::new();
        for l in found {
            let to = if way == Way::Up { &l.parent } else { &l.child };
            if !seen.contains(to) && next.get(to).is_none_or(|had| (l.at, &l) < (had.at, had)) {
                next.insert(to.clone(), l);
            }
        }
        if next.is_empty() {
            return Ok(trail);
        }
        if far > farthest {
            break;
        }
        edge.clear();
        for (to, l) in next {
            seen.insert(to.clone());
            if !may_open(&to) {
                trail.hidden = true;
                continue;
            }
            if trail.steps.len() == most {
                trail.cut = true;
                return Ok(trail);
            }
            let from = if way == Way::Up { l.child } else { l.parent };
            trail.steps.push(Step { id: to.clone(), far, from, how: l.how, at: l.at });
            edge.push(to);
        }
        if edge.is_empty() {
            return Ok(trail);
        }
    }
    trail.cut = true;
    Ok(trail)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(child: &str, parent: &str, at: i64) -> Link {
        Link { child: child.into(), parent: parent.into(), how: How::Forked, at }
    }
    fn ask(all: &[Link], start: &str, way: Way, may: impl Fn(&str) -> bool) -> (Trail, u32) {
        let mut asked = 0;
        let t = follow(start, way, 1000, 50, |of| {
            asked += 1;
            Ok::<_, ()>(all.iter().filter(|l| of.contains(if way == Way::Up { &l.child } else { &l.parent })).cloned().collect())
        }, may).unwrap();
        (t, asked)
    }
    fn ids(t: &Trail) -> Vec<(&str, u32)> {
        t.steps.iter().map(|s| (s.id.as_str(), s.far)).collect()
    }

    /// Two hundred chains made at random, with things in common and loops, against a plain search.
    #[test]
    fn two_hundred_trails_are_exact() {
        let mut seed = 7u64;
        let mut roll = |n: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let mut steps = 0;
        for _ in 0..200 {
            let n = 5 + roll(30);
            let all: Vec<Link> = (0..n * 2).map(|i| link(&format!("a{}", roll(n)), &format!("a{}", roll(n)), i as i64)).collect();
            for way in [Way::Up, Way::Down] {
                let (t, _) = ask(&all, "a0", way, |_| true);
                // The plain way: distances spread until nothing changes.
                let mut far: BTreeMap<String, u32> = [("a0".to_string(), 0)].into();
                loop {
                    let before = far.clone();
                    for l in &all {
                        let (from, to) = if way == Way::Up { (&l.child, &l.parent) } else { (&l.parent, &l.child) };
                        if let Some(d) = far.get(from).copied() {
                            let e = far.entry(to.clone()).or_insert(d + 1);
                            *e = (*e).min(d + 1);
                        }
                    }
                    if before == far {
                        break;
                    }
                }
                far.remove("a0");
                assert_eq!(t.steps.iter().map(|s| (s.id.clone(), s.far)).collect::<BTreeMap<_, _>>(), far);
                assert_eq!(t.steps.len(), far.len(), "each once");
                assert!(!t.hidden && !t.cut);
                for s in &t.steps {
                    let l = |a: &str, b: &str| if way == Way::Up { (a.to_string(), b.to_string()) } else { (b.to_string(), a.to_string()) };
                    let (child, parent) = l(&s.from, &s.id);
                    assert!(all.iter().any(|x| x.child == child && x.parent == parent && x.at == s.at), "every step is a real link");
                }
                steps += far.len();
            }
        }
        assert!(steps > 1000, "{steps}");
    }

    #[test]
    fn what_the_asker_may_not_open_ends_the_trail_and_is_not_named() {
        let all = [link("app", "table", 1), link("table", "payroll", 2), link("payroll", "report", 3)];
        let (t, _) = ask(&all, "app", Way::Up, |id| id != "payroll");
        assert_eq!(ids(&t), [("table", 1)], "nor is the report behind it, though they may open that");
        assert!(t.hidden);
        assert!(!format!("{t:?}").contains("payroll"));
        let (t, _) = ask(&all, "app", Way::Up, |_| true);
        assert_eq!((ids(&t), t.hidden), (vec![("table", 1), ("payroll", 2), ("report", 3)], false));
        assert_eq!(ids(&ask(&all, "payroll", Way::Down, |_| true).0), [("table", 1), ("app", 2)]);
    }

    #[test]
    fn a_wide_trail_costs_one_question_for_each_link_of_distance_and_says_when_it_stopped() {
        let all: Vec<Link> = (0..900).map(|i| link(&format!("use{i}"), "clip", i)).collect();
        let (t, asked) = ask(&all, "clip", Way::Down, |_| true);
        assert_eq!((t.steps.len(), t.cut, asked), (900, false, 2));
        let few = follow("clip", Way::Down, 100, 50, |of| Ok::<_, ()>(all.iter().filter(|l| of.contains(&l.parent)).cloned().collect()), |_| true).unwrap();
        assert_eq!((few.steps.len(), few.cut), (100, true));
        let chain: Vec<Link> = (0..60).map(|i| link(&format!("v{i}"), &format!("v{}", i + 1), 0)).collect();
        let far = |n| follow("v0", Way::Up, 1000, n, |of| Ok::<_, ()>(chain.iter().filter(|l| of.contains(&l.child)).cloned().collect()), |_| true).unwrap();
        assert_eq!((far(10).steps.len(), far(10).cut), (10, true));
        assert_eq!((far(60).steps.len(), far(60).cut), (60, false), "the whole of it, and it says so");
    }
}
