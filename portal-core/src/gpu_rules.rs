//! The team's request rules (DESIGN §11.2): what team admins tick, which every plan somebody
//! asks for (and every change asking for more) is held against, as it is filled in and when it
//! is sent:
//!
//! ```text
//! if any ticked reject item holds:  turned down on the spot, nothing is kept
//! elif every ticked accept item does (and at least one is ticked): approved on its own
//! else:                             it waits for whoever approves
//! ```
//!
//! Every item is a number about what is asked for against a limit: a reject item holds when
//! it is over its limit, an accept item when it is within it. Some items only say yes or no
//! (counted as 1 or 0, with the limit 0). The items are a fixed list; tags (crate::tag) are
//! what some of them count by.

use std::collections::BTreeMap;

use crate::error::{invalid, Result};

/// One number about what is asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Measure {
    /// How long, in days, counted from now for one that has started. A plan with no end has
    /// none: it is never over nor within any limit.
    Days,
    /// GPUs in it.
    Gpus,
    /// GPUs its requester has at that time: in it and in the other approved plans they asked
    /// for that overlap it, each GPU once. A plan stays its requester's whoever changes it.
    RequesterGpus,
    /// Approved plans of other holders on some of the same GPUs at an overlapping time.
    Conflicts,
    /// Those of them that are not tagged `shareable`.
    Unshared,
    /// Its GPUs tagged `require-review`.
    ReviewGpus,
    /// 1 when it is for somebody's own user group.
    Personal,
}

impl Measure {
    pub const ALL: [Measure; 7] = [
        Measure::Days,
        Measure::Gpus,
        Measure::RequesterGpus,
        Measure::Conflicts,
        Measure::Unshared,
        Measure::ReviewGpus,
        Measure::Personal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Measure::Days => "days",
            Measure::Gpus => "gpus",
            Measure::RequesterGpus => "requester_gpus",
            Measure::Conflicts => "conflicts",
            Measure::Unshared => "unshared_conflicts",
            Measure::ReviewGpus => "review_gpus",
            Measure::Personal => "personal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == s)
    }

    /// Only yes or no: ticked, its limit is 0.
    pub fn flag(self) -> bool {
        matches!(
            self,
            Measure::Conflicts | Measure::Unshared | Measure::ReviewGpus | Measure::Personal
        )
    }
}

/// The items a team may tick, in the order pages show them.
pub const REJECT_ITEMS: [Measure; 5] = [
    Measure::Days,
    Measure::Personal,
    Measure::Unshared,
    Measure::Gpus,
    Measure::RequesterGpus,
];
pub const ACCEPT_ITEMS: [Measure; 5] = [
    Measure::Days,
    Measure::Gpus,
    Measure::RequesterGpus,
    Measure::Conflicts,
    Measure::ReviewGpus,
];

/// The largest limit an item may have.
const MAX_LIMIT: u32 = 3650;

/// The ticked items with their limits.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuRules {
    pub reject: BTreeMap<Measure, u32>,
    pub accept: BTreeMap<Measure, u32>,
}

/// What is asked for, as the items count it.
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// `None`: no end.
    pub days: Option<f64>,
    pub gpus: usize,
    pub requester_gpus: usize,
    pub conflicts: usize,
    pub unshared: usize,
    pub review_gpus: usize,
    pub personal: bool,
}

impl Facts {
    pub fn value(&self, m: Measure) -> Option<f64> {
        match m {
            Measure::Days => self.days,
            Measure::Gpus => Some(self.gpus as f64),
            Measure::RequesterGpus => Some(self.requester_gpus as f64),
            Measure::Conflicts => Some(self.conflicts as f64),
            Measure::Unshared => Some(self.unshared as f64),
            Measure::ReviewGpus => Some(self.review_gpus as f64),
            Measure::Personal => Some(if self.personal { 1.0 } else { 0.0 }),
        }
    }
}

/// An item and how what is asked for stands against it.
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    pub measure: Measure,
    pub limit: u32,
    /// `None`: days of a plan with no end.
    pub value: Option<f64>,
}

/// What becomes of something asked for.
#[derive(Debug, Clone, PartialEq)]
pub enum Screen {
    /// The reject items that hold.
    Reject(Vec<Hit>),
    Accept,
    /// The accept items that do not hold; none when no accept item is ticked.
    Review(Vec<Hit>),
}

impl GpuRules {
    /// Every item in its list, with a limit it may have.
    pub fn new(reject: BTreeMap<Measure, u32>, accept: BTreeMap<Measure, u32>) -> Result<GpuRules> {
        for (list, items, name) in [(&reject, &REJECT_ITEMS, "reject"), (&accept, &ACCEPT_ITEMS, "accept")] {
            for (m, n) in list {
                if !items.contains(m) {
                    return invalid(format!("{} is not an item of {name}", m.as_str()));
                }
                if m.flag() && *n != 0 {
                    return invalid(format!("{} is ticked or not: its limit is 0", m.as_str()));
                }
                if *n > MAX_LIMIT {
                    return invalid(format!("a limit is at most {MAX_LIMIT}"));
                }
            }
        }
        Ok(GpuRules { reject, accept })
    }

    /// As the database keeps them: `{"reject": {"days": 28, …}, "accept": {…}}`.
    pub fn from_json(s: &str) -> Option<GpuRules> {
        let v: serde_json::Value = serde_json::from_str(s).ok()?;
        let list = |key: &str| -> Option<BTreeMap<Measure, u32>> {
            let mut out = BTreeMap::new();
            for (k, n) in v.get(key)?.as_object()? {
                out.insert(Measure::parse(k)?, u32::try_from(n.as_u64()?).ok()?);
            }
            Some(out)
        };
        Some(GpuRules {
            reject: list("reject")?,
            accept: list("accept")?,
        })
    }

    pub fn to_json(&self) -> serde_json::Value {
        let list = |m: &BTreeMap<Measure, u32>| {
            serde_json::Value::Object(m.iter().map(|(k, n)| (k.as_str().to_string(), (*n).into())).collect())
        };
        serde_json::json!({ "reject": list(&self.reject), "accept": list(&self.accept) })
    }

    pub fn screen(&self, f: &Facts) -> Screen {
        let hit = |(m, n): (&Measure, &u32)| Hit {
            measure: *m,
            limit: *n,
            value: f.value(*m),
        };
        let over: Vec<Hit> = self
            .reject
            .iter()
            .map(hit)
            .filter(|h| h.value.is_some_and(|v| v > f64::from(h.limit)))
            .collect();
        if !over.is_empty() {
            return Screen::Reject(over);
        }
        let unmet: Vec<Hit> = self
            .accept
            .iter()
            .map(hit)
            .filter(|h| h.value.is_none_or(|v| v > f64::from(h.limit)))
            .collect();
        if self.accept.is_empty() || !unmet.is_empty() {
            Screen::Review(unmet)
        } else {
            Screen::Accept
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Measure::*;

    fn rules() -> GpuRules {
        GpuRules::new(
            [(Days, 28), (Personal, 0), (Unshared, 0)].into(),
            [
                (Days, 2),
                (Gpus, 2),
                (RequesterGpus, 2),
                (Conflicts, 0),
                (ReviewGpus, 0),
            ]
            .into(),
        )
        .unwrap()
    }

    fn asked(days: Option<f64>, gpus: usize, mine: usize) -> Facts {
        Facts {
            days,
            gpus,
            requester_gpus: mine,
            ..Default::default()
        }
    }

    #[test]
    fn as_the_team_ticks_them() {
        let r = rules();
        assert_eq!(r.screen(&asked(Some(2.0), 2, 2)), Screen::Accept);
        // over two days, three GPUs, more than two in the requester's name: somebody looks
        for (f, first, misses) in [
            (asked(Some(2.5), 1, 1), Days, 1),
            (asked(Some(1.0), 3, 3), Gpus, 2),
            (asked(Some(1.0), 1, 3), RequesterGpus, 1),
        ] {
            assert!(matches!(r.screen(&f), Screen::Review(u) if u[0].measure == first && u.len() == misses));
        }
        let gpu = Facts {
            review_gpus: 1,
            ..asked(Some(1.0), 1, 1)
        };
        assert_eq!(
            r.screen(&gpu),
            Screen::Review(vec![Hit {
                measure: ReviewGpus,
                limit: 0,
                value: Some(1.0)
            }])
        );
        // in the way of a plan that shares: looked at; of one that does not: turned down
        let shares = Facts {
            conflicts: 1,
            ..asked(Some(1.0), 1, 1)
        };
        assert!(matches!(r.screen(&shares), Screen::Review(_)));
        let blocks = Facts {
            conflicts: 2,
            unshared: 1,
            ..asked(Some(1.0), 1, 1)
        };
        assert!(matches!(r.screen(&blocks), Screen::Reject(h) if h[0].measure == Unshared));
        let own = Facts {
            personal: true,
            ..asked(Some(1.0), 1, 1)
        };
        assert!(matches!(r.screen(&own), Screen::Reject(h) if h[0].measure == Personal));
        assert!(matches!(r.screen(&asked(Some(30.0), 1, 1)), Screen::Reject(h) if h[0].measure == Days));
        // no end: neither too long nor short enough
        assert_eq!(
            r.screen(&asked(None, 1, 1)),
            Screen::Review(vec![Hit {
                measure: Days,
                limit: 2,
                value: None
            }])
        );
        // nothing ticked to accept: everything waits
        let off = GpuRules::new([(Days, 28)].into(), BTreeMap::new()).unwrap();
        assert_eq!(off.screen(&asked(Some(1.0), 1, 1)), Screen::Review(vec![]));
    }

    #[test]
    fn items_in_their_lists() {
        assert!(GpuRules::new([(Conflicts, 0)].into(), BTreeMap::new()).is_err());
        assert!(GpuRules::new(BTreeMap::new(), [(Personal, 0)].into()).is_err());
        assert!(GpuRules::new([(Unshared, 1)].into(), BTreeMap::new()).is_err());
        assert!(GpuRules::new([(Days, 5000)].into(), BTreeMap::new()).is_err());
        let r = rules();
        assert_eq!(GpuRules::from_json(&r.to_json().to_string()), Some(r));
        assert_eq!(
            GpuRules::from_json(r#"{"reject":{"days":14},"accept":{}}"#),
            Some(GpuRules::new([(Days, 14)].into(), BTreeMap::new()).unwrap())
        );
        assert_eq!(GpuRules::from_json(r#"{"reject":{"weeks":1},"accept":{}}"#), None);
    }
}
