//! Works out who is on call at a given moment.
//!
//! The rotation cycles through `rotation.members`, one shift of
//! `shift_length` each, starting at `rotation.start`. Overrides replace the
//! rotation for their window; when overrides overlap, the later entry in the
//! config wins.

use std::collections::HashMap;

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use crate::config::{Config, Override, Person, RotationConfig, Target};

#[derive(Debug, Clone)]
pub struct Schedule {
    people: HashMap<String, Person>,
    rotation: RotationConfig,
    overrides: Vec<Override>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OnCall {
    pub person: Person,
    /// When the schedule next changes: the end of this shift or override, or
    /// the start of an override that takes over first. That override may
    /// name the same person, in which case they stay on call past `until`.
    pub until: Timestamp,
    pub is_override: bool,
}

/// A stretch of time one person is on call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Shift {
    pub person: String,
    pub start: Timestamp,
    pub end: Timestamp,
    pub is_override: bool,
}

/// How many schedule changes [`Schedule::shifts`] steps through, so a very
/// short `shift_length` can't make one request walk millions of shifts.
const MAX_CHANGES: usize = 1000;

impl Schedule {
    /// Assumes `cfg` has been validated (all referenced people exist).
    pub fn new(cfg: &Config) -> Self {
        Self {
            people: cfg
                .people
                .iter()
                .map(|p| (p.name.clone(), p.clone()))
                .collect(),
            rotation: cfg.rotation.clone(),
            overrides: cfg.overrides.clone(),
        }
    }

    fn shift_secs(&self) -> i64 {
        self.rotation.shift_length.as_secs() as i64
    }

    /// Index of the rotation shift containing `at` (may be negative before start).
    fn slot(&self, at: Timestamp) -> i64 {
        (at.as_second() - self.rotation.start.as_second()).div_euclid(self.shift_secs())
    }

    fn member(&self, slot: i64) -> &Person {
        let members = &self.rotation.members;
        let name = &members[slot.rem_euclid(members.len() as i64) as usize];
        &self.people[name]
    }

    fn slot_end(&self, slot: i64) -> Timestamp {
        self.rotation.start + SignedDuration::from_secs((slot + 1) * self.shift_secs())
    }

    /// The override in effect at `at`, with its index (later entries win).
    fn active_override(&self, at: Timestamp) -> Option<(usize, &Override)> {
        self.overrides
            .iter()
            .enumerate()
            .rev()
            .find(|(_, o)| o.start <= at && at < o.end)
    }

    /// `end`, or the earliest start of one of `overrides` that falls inside
    /// `(at, end)` if one does: that override takes over before `end`.
    fn cut_short(overrides: &[Override], at: Timestamp, end: Timestamp) -> Timestamp {
        overrides
            .iter()
            .map(|o| o.start)
            .filter(|&start| at < start && start < end)
            .fold(end, Ord::min)
    }

    pub fn oncall_at(&self, at: Timestamp) -> OnCall {
        if let Some((i, o)) = self.active_override(at) {
            // Only later entries win over this override.
            let until = Self::cut_short(&self.overrides[i + 1..], at, o.end);
            return OnCall {
                person: self.people[&o.person].clone(),
                until,
                is_override: true,
            };
        }
        let slot = self.slot(at);
        // Any override takes over from the rotation.
        let until = Self::cut_short(&self.overrides, at, self.slot_end(slot));
        OnCall {
            person: self.member(slot).clone(),
            until,
            is_override: false,
        }
    }

    /// The backup: whoever is next in the rotation after the current shift.
    /// If that happens to be the person currently on call (because of an
    /// override), skip ahead so the backup is a different person when possible.
    pub fn next_at(&self, at: Timestamp) -> &Person {
        let current = self.oncall_at(at).person;
        let slot = self.slot(at);
        let n = self.rotation.members.len() as i64;
        (1..=n)
            .map(|i| self.member(slot + i))
            .find(|p| **p != current)
            .unwrap_or_else(|| self.member(slot + 1))
    }

    /// Who is on call from `from` until `to`, in order. Back-to-back
    /// stretches for the same person, both from the rotation or both from
    /// overrides, are merged. Stops early, before `to`, after
    /// [`MAX_CHANGES`] schedule changes.
    pub fn shifts(&self, from: Timestamp, to: Timestamp) -> Vec<Shift> {
        let mut out: Vec<Shift> = Vec::new();
        let mut at = from;
        for _ in 0..MAX_CHANGES {
            if at >= to {
                break;
            }
            let oc = self.oncall_at(at);
            // `until` is always after `at`, so this moves forward.
            let end = oc.until.min(to);
            match out.last_mut() {
                Some(last)
                    if last.person == oc.person.name && last.is_override == oc.is_override =>
                {
                    last.end = end
                }
                _ => out.push(Shift {
                    person: oc.person.name,
                    start: at,
                    end,
                    is_override: oc.is_override,
                }),
            }
            at = end;
        }
        out
    }

    pub fn resolve(&self, target: &Target, at: Timestamp) -> Person {
        match target {
            Target::OnCall => self.oncall_at(at).person,
            Target::Next => self.next_at(at).clone(),
            Target::Person(name) => self.people[name].clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn cfg(overrides: &str) -> Config {
        Config::parse(&format!(
            r#"
server: {{ public_url: "https://x", webhook_token: t }}
provider: {{ type: log }}
people:
  - {{ name: alice, phone: "+15550000001" }}
  - {{ name: bob, phone: "+15550000002" }}
  - {{ name: carol, phone: "+15550000003" }}
rotation:
  start: 2026-01-05T09:00:00-06:00
  shift_length: 7d
  members: [alice, bob, carol]
{overrides}
escalation:
  ack_timeout: 5m
  steps: [{{ target: oncall }}]
"#
        ))
        .unwrap()
    }

    fn t(s: &str) -> Timestamp {
        s.parse().unwrap()
    }

    #[test]
    fn rotates_weekly() {
        let s = Schedule::new(&cfg(""));
        assert_eq!(
            s.oncall_at(t("2026-01-05T09:00:00-06:00")).person.name,
            "alice"
        );
        assert_eq!(
            s.oncall_at(t("2026-01-12T08:59:59-06:00")).person.name,
            "alice"
        );
        assert_eq!(
            s.oncall_at(t("2026-01-12T09:00:00-06:00")).person.name,
            "bob"
        );
        assert_eq!(
            s.oncall_at(t("2026-01-19T09:00:00-06:00")).person.name,
            "carol"
        );
        assert_eq!(
            s.oncall_at(t("2026-01-26T09:00:00-06:00")).person.name,
            "alice"
        );
        assert_eq!(
            s.oncall_at(t("2026-01-07T00:00:00Z")).until,
            t("2026-01-12T09:00:00-06:00")
        );
    }

    #[test]
    fn lists_shifts_with_overrides() {
        let s = Schedule::new(&cfg(r#"overrides:
  - { person: carol, start: 2026-01-14T00:00:00Z, end: 2026-01-15T00:00:00Z }"#));
        let shift = |person: &str, start: &str, end: &str, is_override: bool| Shift {
            person: person.into(),
            start: t(start),
            end: t(end),
            is_override,
        };
        assert_eq!(
            s.shifts(t("2026-01-10T00:00:00Z"), t("2026-01-20T00:00:00Z")),
            [
                shift(
                    "alice",
                    "2026-01-10T00:00:00Z",
                    "2026-01-12T15:00:00Z",
                    false
                ),
                shift("bob", "2026-01-12T15:00:00Z", "2026-01-14T00:00:00Z", false),
                shift(
                    "carol",
                    "2026-01-14T00:00:00Z",
                    "2026-01-15T00:00:00Z",
                    true
                ),
                shift("bob", "2026-01-15T00:00:00Z", "2026-01-19T15:00:00Z", false),
                shift(
                    "carol",
                    "2026-01-19T15:00:00Z",
                    "2026-01-20T00:00:00Z",
                    false
                ),
            ]
        );
    }

    #[test]
    fn handles_times_before_start() {
        let s = Schedule::new(&cfg(""));
        // One shift before start wraps around to the last member.
        assert_eq!(s.oncall_at(t("2026-01-01T00:00:00Z")).person.name, "carol");
    }

    #[test]
    fn next_is_following_member() {
        let s = Schedule::new(&cfg(""));
        assert_eq!(s.next_at(t("2026-01-06T00:00:00Z")).name, "bob");
        assert_eq!(s.next_at(t("2026-01-20T00:00:00Z")).name, "alice");
    }

    #[test]
    fn override_takes_precedence() {
        let s = Schedule::new(&cfg(r#"overrides:
  - { person: bob, start: 2026-01-06T00:00:00Z, end: 2026-01-07T00:00:00Z }"#));
        let at = t("2026-01-06T12:00:00Z");
        let oc = s.oncall_at(at);
        assert_eq!(oc.person.name, "bob");
        assert!(oc.is_override);
        assert_eq!(oc.until, t("2026-01-07T00:00:00Z"));
        // bob is covering, so the backup skips bob and goes to carol.
        assert_eq!(s.next_at(at).name, "carol");
        assert_eq!(s.oncall_at(t("2026-01-07T00:00:00Z")).person.name, "alice");
    }

    #[test]
    fn shift_until_stops_at_next_override() {
        // alice's shift runs 2026-01-05T15:00Z to 2026-01-12T15:00Z.
        let s = Schedule::new(&cfg(r#"overrides:
  - { person: carol, start: 2026-01-05T16:00:00Z, end: 2026-01-05T18:00:00Z }
  - { person: bob, start: 2026-01-08T00:00:00Z, end: 2026-01-09T00:00:00Z }
  - { person: carol, start: 2026-01-20T00:00:00Z, end: 2026-01-21T00:00:00Z }"#));
        // The past override and the one after the shift don't count.
        let oc = s.oncall_at(t("2026-01-06T00:00:00Z"));
        assert_eq!(oc.person.name, "alice");
        assert!(!oc.is_override);
        assert_eq!(oc.until, t("2026-01-08T00:00:00Z"));
        // After the override, alice runs to the end of her shift.
        let oc = s.oncall_at(t("2026-01-09T00:00:00Z"));
        assert_eq!(oc.person.name, "alice");
        assert_eq!(oc.until, t("2026-01-12T15:00:00Z"));
    }

    #[test]
    fn override_until_stops_at_later_winning_override() {
        let s = Schedule::new(&cfg(r#"overrides:
  - { person: bob, start: 2026-01-06T00:00:00Z, end: 2026-01-10T00:00:00Z }
  - { person: carol, start: 2026-01-08T00:00:00Z, end: 2026-01-09T00:00:00Z }"#));
        let oc = s.oncall_at(t("2026-01-07T00:00:00Z"));
        assert_eq!(oc.person.name, "bob");
        assert_eq!(oc.until, t("2026-01-08T00:00:00Z"));
        let oc = s.oncall_at(t("2026-01-08T12:00:00Z"));
        assert_eq!(oc.person.name, "carol");
        assert_eq!(oc.until, t("2026-01-09T00:00:00Z"));
        let oc = s.oncall_at(t("2026-01-09T00:00:00Z"));
        assert_eq!(oc.person.name, "bob");
        assert_eq!(oc.until, t("2026-01-10T00:00:00Z"));
    }

    #[test]
    fn earlier_override_does_not_cut_short_a_later_one() {
        // carol's override is listed first, so bob's wins while both apply.
        let s = Schedule::new(&cfg(r#"overrides:
  - { person: carol, start: 2026-01-08T00:00:00Z, end: 2026-01-09T00:00:00Z }
  - { person: bob, start: 2026-01-06T00:00:00Z, end: 2026-01-10T00:00:00Z }"#));
        let oc = s.oncall_at(t("2026-01-07T00:00:00Z"));
        assert_eq!(oc.person.name, "bob");
        assert_eq!(oc.until, t("2026-01-10T00:00:00Z"));
        assert_eq!(s.oncall_at(t("2026-01-08T12:00:00Z")).person.name, "bob");
    }

    #[test]
    fn until_boundaries() {
        // alice's shift ends 2026-01-12T15:00Z; bob's override starts exactly then.
        let s = Schedule::new(&cfg(r#"overrides:
  - { person: carol, start: 2026-01-06T00:00:00Z, end: 2026-01-10T00:00:00Z }
  - { person: bob, start: 2026-01-07T00:00:00Z, end: 2026-01-08T00:00:00Z }
  - { person: bob, start: 2026-01-12T15:00:00Z, end: 2026-01-13T00:00:00Z }"#));
        // An override starting exactly at `at` is already in effect.
        let oc = s.oncall_at(t("2026-01-07T00:00:00Z"));
        assert_eq!(oc.person.name, "bob");
        assert_eq!(oc.until, t("2026-01-08T00:00:00Z"));
        // carol's earlier-listed override, active since before `at`, resumes
        // when bob's ends.
        let oc = s.oncall_at(t("2026-01-08T00:00:00Z"));
        assert_eq!(oc.person.name, "carol");
        assert_eq!(oc.until, t("2026-01-10T00:00:00Z"));
        // An override starting exactly at the shift end doesn't move `until`.
        let oc = s.oncall_at(t("2026-01-11T00:00:00Z"));
        assert_eq!(oc.person.name, "alice");
        assert_eq!(oc.until, t("2026-01-12T15:00:00Z"));
    }
}
