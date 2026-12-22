//! Entries that set one value to different data.
//!
//! Each restore by one such entry is drift to the other, so two of them fight
//! until the enforcer calls one contested (decision 61). The service refuses
//! to turn on a second entry that would clash with one already on, and a
//! profile saved before that rule can still hold a pair. Both questions are
//! answered here, over plain data, so they need no system and no fake.
//!
//! Entries are given in priority order: where two clash, the earlier one is
//! the one that keeps its value.

use std::borrow::Cow;

use syspilot_proto::action::Action;

/// An entry that is on, with what it sets.
#[derive(Debug, Clone)]
pub struct Claimant<'a> {
    /// Tweak or custom action ID.
    pub id: &'a str,
    /// Name the user knows it by.
    pub title: &'a str,
    /// What it sets.
    pub actions: Cow<'a, [Action]>,
}

/// Two entries that set one value to different data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clash {
    /// ID of the entry that comes first in priority.
    pub first_id: String,
    /// Name of the entry that comes first.
    pub first_title: String,
    /// ID of the entry that comes later.
    pub second_id: String,
    /// Name of the entry that comes later.
    pub second_title: String,
    /// What they both set, as [`Action::conflict_target`] names it.
    pub target: String,
}

impl Claimant<'_> {
    /// What this entry and `other` both set to different data, if anything.
    fn clash_with(&self, other: &Claimant<'_>) -> Option<Clash> {
        let target = self
            .actions
            .iter()
            .flat_map(|ours| other.actions.iter().map(move |theirs| (ours, theirs)))
            .find_map(|(ours, theirs)| ours.conflict_target(theirs))?;
        Some(Clash {
            first_id: self.id.to_owned(),
            first_title: self.title.to_owned(),
            second_id: other.id.to_owned(),
            second_title: other.title.to_owned(),
            target,
        })
    }
}

/// Every pair among `claimants` that sets one value to different data, the
/// earlier of each pair first. Used to judge a change: it asks about the
/// entries the change involves, whatever else already clashes.
pub fn clashes(claimants: &[Claimant<'_>]) -> Vec<Clash> {
    let mut found = Vec::new();
    for (position, first) in claimants.iter().enumerate() {
        found
            .extend(claimants[position + 1..].iter().filter_map(|second| first.clash_with(second)));
    }
    found
}

/// The entries that must not be enforced because they clash with an earlier
/// one that is, each with the clash that rules it out (it is the `second`).
///
/// An entry that clashes only with a refused one is not refused: the refused
/// one sets nothing, so there is no fight to avoid.
pub fn refused_by_an_earlier(claimants: &[Claimant<'_>]) -> Vec<Clash> {
    let mut kept: Vec<&Claimant<'_>> = Vec::new();
    let mut refused = Vec::new();
    for claimant in claimants {
        match kept.iter().find_map(|earlier| earlier.clash_with(claimant)) {
            Some(clash) => refused.push(clash),
            None => kept.push(claimant),
        }
    }
    refused
}

#[cfg(test)]
mod tests {
    use syspilot_proto::action::{RegData, RegistryAction, Scope};

    use super::*;

    fn set(name: &str, data: u32) -> Action {
        Action::Registry(RegistryAction {
            scope: Scope::Machine,
            key: r"SOFTWARE\SysPilot-Test\Clash".into(),
            name: name.into(),
            data: RegData::Dword(data),
        })
    }

    fn claimant<'a>(id: &'a str, actions: &'a [Action]) -> Claimant<'a> {
        Claimant { id, title: id, actions: Cow::Borrowed(actions) }
    }

    #[test]
    fn two_entries_that_set_one_value_to_different_data_clash() {
        let (a, b) = ([set("V", 0)], [set("V", 1)]);
        let found = clashes(&[claimant("a", &a), claimant("b", &b)]);
        assert_eq!(
            found,
            [Clash {
                first_id: "a".into(),
                first_title: "a".into(),
                second_id: "b".into(),
                second_title: "b".into(),
                target: r"HKLM\SOFTWARE\SysPilot-Test\Clash\V".into(),
            }],
            "(a sets V to 0, b to 1): expected one clash, a first"
        );
    }

    #[test]
    fn the_same_data_or_another_value_is_no_clash() {
        let (a, same, other) = ([set("V", 0)], [set("V", 0)], [set("W", 1)]);
        let found =
            clashes(&[claimant("a", &a), claimant("same", &same), claimant("other", &other)]);
        assert_eq!(found, [], "(same data, other value): expected no clash");
    }

    #[test]
    fn one_action_among_several_is_enough() {
        let (a, b) = ([set("V", 0), set("W", 0)], [set("X", 1), set("W", 2)]);
        let found = clashes(&[claimant("a", &a), claimant("b", &b)]);
        assert_eq!(
            found.iter().map(|clash| clash.target.as_str()).collect::<Vec<_>>(),
            [r"HKLM\SOFTWARE\SysPilot-Test\Clash\W"],
            "(second actions of both): expected the clash on W"
        );
    }

    #[test]
    fn every_pair_is_listed() {
        let (a, b, c) = ([set("V", 0)], [set("V", 1)], [set("V", 2)]);
        let found = clashes(&[claimant("a", &a), claimant("b", &b), claimant("c", &c)]);
        let pairs: Vec<_> =
            found.iter().map(|c| (c.first_id.as_str(), c.second_id.as_str())).collect();
        assert_eq!(pairs, [("a", "b"), ("a", "c"), ("b", "c")]);
    }

    #[test]
    fn the_later_entry_of_a_pair_is_refused() {
        let (a, b) = ([set("V", 0)], [set("V", 1)]);
        let refused = refused_by_an_earlier(&[claimant("a", &a), claimant("b", &b)]);
        let ids: Vec<_> =
            refused.iter().map(|c| (c.first_id.as_str(), c.second_id.as_str())).collect();
        assert_eq!(ids, [("a", "b")], "(a before b): expected b refused for a");
    }

    #[test]
    fn an_entry_that_clashes_only_with_a_refused_one_stays() {
        // b clashes with a and c; c clashes with b only. With b refused, c
        // fights nobody.
        let (a, b, c) = ([set("V", 0)], [set("V", 1), set("W", 1)], [set("W", 2)]);
        let refused =
            refused_by_an_earlier(&[claimant("a", &a), claimant("b", &b), claimant("c", &c)]);
        let ids: Vec<_> = refused.iter().map(|c| c.second_id.as_str()).collect();
        assert_eq!(ids, ["b"], "(c clashes only with refused b): expected only b refused");
    }

    #[test]
    fn nothing_is_refused_without_a_clash() {
        let (a, b) = ([set("V", 0)], [set("V", 0)]);
        assert_eq!(refused_by_an_earlier(&[claimant("a", &a), claimant("b", &b)]), []);
        assert_eq!(refused_by_an_earlier(&[]), []);
    }
}
