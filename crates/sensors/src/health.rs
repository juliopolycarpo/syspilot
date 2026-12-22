//! Which features' sensors keep failing to read.

use syspilot_hw::Provider;
use syspilot_proto::message::{Feature, FeatureProblem};

/// The report's features and which of them the service was last told fail.
pub struct ReadHealth {
    /// As probed.
    features: Vec<Feature>,
    /// The keys of the failing ones, in the order of the providers.
    told: Vec<&'static str>,
}

impl ReadHealth {
    /// Nothing fails yet.
    pub fn new(features: Vec<Feature>) -> Self {
        Self { features, told: Vec::new() }
    }

    /// The features to send, when `failing` names other features than the
    /// last call did. A new reason for the same feature is not a change: the
    /// service would tell every client about each one.
    pub fn changed<'a>(
        &mut self,
        failing: impl Iterator<Item = (&'static str, &'a dyn Provider)> + Clone,
    ) -> Option<Vec<Feature>> {
        if failing.clone().map(|(key, _)| key).eq(self.told.iter().copied()) {
            return None;
        }
        self.told = failing.clone().map(|(key, _)| key).collect();
        let mut features = self.features.clone();
        for (key, provider) in failing {
            if let Some(feature) = features.iter_mut().find(|feature| feature.key == key) {
                feature.available = false;
                feature.problem = Some(FeatureProblem::Unreadable);
                feature.detail = provider.last_problem().unwrap_or_default();
            }
        }
        Some(features)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use syspilot_hw::SensorSpec;

    /// A provider that only says why it can't read.
    struct FakeUnreadProvider(&'static str);

    impl Provider for FakeUnreadProvider {
        fn sensors(&self) -> Vec<SensorSpec> {
            Vec::new()
        }
        fn sample(&mut self, _out: &mut Vec<Option<f64>>) {}
        fn last_problem(&self) -> Option<String> {
            Some(self.0.to_owned())
        }
    }

    fn board() -> Feature {
        Feature {
            key: "board-sensors".into(),
            title: "Motherboard fans and temperatures".into(),
            available: true,
            detail: "Fake chip".into(),
            problem: None,
        }
    }

    #[test]
    fn features_are_sent_only_when_which_of_them_fail_changes() {
        let mut health = ReadHealth::new(vec![board()]);
        let held = FakeUnreadProvider("the bus is held");
        let silent = FakeUnreadProvider("the chip is silent");
        fn failing(
            provider: &dyn Provider,
        ) -> impl Iterator<Item = (&'static str, &dyn Provider)> + Clone {
            std::iter::once(("board-sensors", provider))
        }
        assert_eq!(health.changed(std::iter::empty()), None);

        let unread = Feature {
            available: false,
            detail: "the bus is held".into(),
            problem: Some(FeatureProblem::Unreadable),
            ..board()
        };
        assert_eq!(health.changed(failing(&held)), Some(vec![unread]));
        let again = health.changed(failing(&silent));
        assert_eq!(
            again, None,
            "(same feature, new reason): expected nothing | received: {again:?}"
        );
        assert_eq!(health.changed(std::iter::empty()), Some(vec![board()]));
    }
}
