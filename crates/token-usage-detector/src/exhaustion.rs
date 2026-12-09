//! The shared exhaustion vocabulary: why work cannot continue.
//!
//! Host adapters and upstream gateways report a `failureClass` on a provider refusal
//! (`quota_exhausted`, `rate_limited`, `model_overloaded`, `auth_expired`)
//! together with an optional `retryAfterMs`. Metera sees the same exhaustion
//! conditions from the other side of the boundary: a host may have a gateway
//! refusal to forward, and a balance read observes a budget or quota cycle
//! whose remaining share reached zero.
//!
//! This module owns the third, window-aware signal Metera contributes:
//! [`BalanceWindowDepleted`] with the wire spelling `balance_window_depleted`.
//! When a host forwards it into a consumer that only knows the four shared
//! refusal classes, [`ExhaustionSignal::refusal_failure_class`] maps it to
//! `quota_exhausted` — the condition from that vocabulary's point of view —
//! while the window and its reset instant stay available here.
//!
//! The two exhaustion shapes are deliberately not interchangeable, and the
//! type system keeps them apart:
//!
//! - [`ExhaustionSignal::RateLimited`] is a transient bucket. The same request
//!   may succeed later, so an advertised retry delay is the useful fact.
//! - [`ExhaustionSignal::BalanceWindowDepleted`] carries a
//!   [`BalanceWindowDepleted`] value: a spent budget or balance cycle.
//!   Retrying before the cycle resets cannot succeed, so the window and its
//!   reset instant are the useful facts.
//!
//! A transient signal has no window field at all, and a [`BalanceWindowDepleted`]
//! value has no retry-delay field at all. The wire decoder still validates
//! that a payload did not mix the two shapes, because a peer is never trusted
//! to have used the richer API.

use serde::de::Error as _;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

use crate::failure::{RecoveryAction, UsageFailure};
use crate::names::is_namespaced;

const STAGE: &str = "usage/exhaustion";

/// The longest reset timestamp accepted, as the provider wrote it.
pub const MAX_RESET_BYTES: usize = 64;

/// The two transport refusal classes and Metera's window-aware extension.
///
/// The two refusal classes keep their published wire spellings; the third is
/// Metera's window-aware addition for a balance read.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ExhaustionClass {
    /// The account or plan has no allowance left.
    QuotaExhausted,
    /// A short-term request or token bucket is in force.
    RateLimited,
    /// A budget or balance cycle was observed at zero remaining.
    BalanceWindowDepleted,
}

impl ExhaustionClass {
    /// The spelling the wire publishes.
    pub const fn wire(self) -> &'static str {
        match self {
            Self::QuotaExhausted => "quota_exhausted",
            Self::RateLimited => "rate_limited",
            Self::BalanceWindowDepleted => "balance_window_depleted",
        }
    }

    /// The inverse of [`wire`](Self::wire): the vocabulary back into the class,
    /// or `None` for a spelling this contract never published.
    pub fn parse(text: &str) -> Option<Self> {
        [
            Self::QuotaExhausted,
            Self::RateLimited,
            Self::BalanceWindowDepleted,
        ]
        .into_iter()
        .find(|class| class.wire() == text)
    }

    /// The `failureClass` for consumers of the four-class refusal vocabulary.
    ///
    /// Metera's window-aware depletion is a quota exhaustion from the four
    /// class vocabulary's point of view; the window detail is Metera's own
    /// addition and never changes the shared refusal class.
    pub const fn refusal_failure_class(self) -> &'static str {
        match self {
            Self::QuotaExhausted | Self::BalanceWindowDepleted => "quota_exhausted",
            Self::RateLimited => "rate_limited",
        }
    }
}

impl fmt::Display for ExhaustionClass {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.wire())
    }
}

impl Serialize for ExhaustionClass {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.wire())
    }
}

impl<'de> Deserialize<'de> for ExhaustionClass {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| D::Error::custom(format_args!("unknown exhaustion class {text:?}")))
    }
}

/// The cycle a [`BalanceWindowDepleted`] report describes.
///
/// Weekly, monthly and session cycles are the periods providers publish for
/// subscription quotas. `Credit` is the pay-as-you-go remainder: a balance
/// rather than a window, but spent in the same cycle-depletion sense and never
/// a transient rate-limit bucket.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DepletionWindow {
    /// A short-lived period the provider resets inside a session or day.
    Session,
    /// A rolling weekly limit.
    Weekly,
    /// A rolling monthly limit.
    Monthly,
    /// The account's pay-as-you-go credit balance.
    Credit,
    /// A named period the provider declares and the vocabulary does not know.
    Custom(String),
}

impl DepletionWindow {
    /// The wire label of the window.
    pub fn id(&self) -> &str {
        match self {
            Self::Session => "session",
            Self::Weekly => "weekly",
            Self::Monthly => "monthly",
            Self::Credit => "credit",
            Self::Custom(label) => label.as_str(),
        }
    }

    /// The inverse of [`id`](Self::id). An unknown label is accepted only when
    /// it is namespaced, so two providers cannot collide on `promo`.
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "session" => Some(Self::Session),
            "weekly" => Some(Self::Weekly),
            "monthly" => Some(Self::Monthly),
            "credit" => Some(Self::Credit),
            _ => is_namespaced(text).then(|| Self::Custom(text.to_owned())),
        }
    }

    fn validate(&self) -> Result<(), UsageFailure> {
        // Nested rather than a let-chain: the crate declares rust-version
        // 1.85 and the MSRV job builds it on that floor.
        if let Self::Custom(label) = self {
            if label.is_empty() || !is_namespaced(label) {
                return Err(crate::failure::refusal("exhaustion_signal_invalid", STAGE)
                    .with_field("window"));
            }
        }
        Ok(())
    }
}

impl fmt::Display for DepletionWindow {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.id())
    }
}

impl Serialize for DepletionWindow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.id())
    }
}

impl<'de> Deserialize<'de> for DepletionWindow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Self::parse(&text)
            .ok_or_else(|| D::Error::custom(format_args!("unknown depletion window {text:?}")))
    }
}

/// A spent budget or balance cycle: the window-aware signal Metera adds to the
/// four-class refusal vocabulary.
///
/// The value has no retry-delay field: a caller waits for the cycle to reset,
/// it does not retry on a transient-bucket delay. This is the shape
/// [`ExhaustionSignal::BalanceWindowDepleted`] carries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BalanceWindowDepleted {
    /// The cycle that was observed spent.
    pub window: DepletionWindow,
    /// When the cycle resets, as the provider wrote it.
    pub resets_at: Option<String>,
}

impl BalanceWindowDepleted {
    /// A spent cycle with the reset instant the provider reported, if any.
    pub fn new(window: DepletionWindow, resets_at: Option<String>) -> Self {
        Self { window, resets_at }
    }

    /// Structural validation: the window label is bounded and namespaced when
    /// custom, and the reset text is bounded.
    pub fn validate(&self) -> Result<(), UsageFailure> {
        self.window.validate()?;
        validate_resets_at(self.resets_at.as_deref())
    }
}

/// One structured exhaustion fact a detector publishes.
///
/// The enum is the structural distinction the shared vocabulary names: a
/// transient `rate_limited` bucket and a `balance_window_depleted` cycle are
/// different variants carrying different facts, not one bag of optional fields
/// a caller could mislabel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExhaustionSignal {
    /// The account or plan has no allowance left.
    QuotaExhausted {
        /// The delay the provider advertised, when it printed one.
        retry_after_ms: Option<u64>,
    },
    /// A short-term bucket is in force; the same request may succeed later.
    RateLimited {
        /// The delay the provider advertised, when it printed one.
        retry_after_ms: Option<u64>,
        /// When the bucket resets, as the provider wrote it.
        resets_at: Option<String>,
    },
    /// A budget or balance cycle was observed at zero remaining.
    BalanceWindowDepleted(BalanceWindowDepleted),
}

impl ExhaustionSignal {
    /// A provider refused because the account or plan has no allowance left.
    pub fn quota_exhausted() -> Self {
        Self::QuotaExhausted {
            retry_after_ms: None,
        }
    }

    /// A short-term bucket is in force; the same request may succeed later.
    pub fn rate_limited(retry_after_ms: Option<u64>) -> Self {
        Self::RateLimited {
            retry_after_ms,
            resets_at: None,
        }
    }

    /// A budget or balance cycle was observed at zero remaining.
    pub fn balance_window_depleted(window: DepletionWindow, resets_at: Option<String>) -> Self {
        Self::BalanceWindowDepleted(BalanceWindowDepleted::new(window, resets_at))
    }

    /// The shared class this signal carries.
    pub const fn class(&self) -> ExhaustionClass {
        match self {
            Self::QuotaExhausted { .. } => ExhaustionClass::QuotaExhausted,
            Self::RateLimited { .. } => ExhaustionClass::RateLimited,
            Self::BalanceWindowDepleted(_) => ExhaustionClass::BalanceWindowDepleted,
        }
    }

    /// The delay the provider advertised, for the variants that carry one.
    pub const fn retry_after_ms(&self) -> Option<u64> {
        match self {
            Self::QuotaExhausted { retry_after_ms } | Self::RateLimited { retry_after_ms, .. } => {
                *retry_after_ms
            }
            Self::BalanceWindowDepleted(_) => None,
        }
    }

    /// When the bucket or cycle resets, when the provider reported it.
    pub fn resets_at(&self) -> Option<&str> {
        match self {
            Self::QuotaExhausted { .. } => None,
            Self::RateLimited { resets_at, .. } => resets_at.as_deref(),
            Self::BalanceWindowDepleted(cycle) => cycle.resets_at.as_deref(),
        }
    }

    /// The spent cycle, present exactly for
    /// [`ExhaustionSignal::BalanceWindowDepleted`].
    pub fn window(&self) -> Option<&DepletionWindow> {
        match self {
            Self::QuotaExhausted { .. } | Self::RateLimited { .. } => None,
            Self::BalanceWindowDepleted(cycle) => Some(&cycle.window),
        }
    }

    /// The shared recovery vocabulary this signal implies.
    pub const fn recovery(&self) -> RecoveryAction {
        match self {
            Self::RateLimited { .. } => RecoveryAction::RetryAfterRecovery,
            Self::QuotaExhausted { .. } | Self::BalanceWindowDepleted(_) => {
                RecoveryAction::ReconcileBeforeRetry
            }
        }
    }

    /// Whether this signal is a transient bucket rather than a spent cycle.
    pub const fn is_transient(&self) -> bool {
        matches!(self, Self::RateLimited { .. })
    }

    /// Whether this signal is a spent budget or balance cycle.
    pub const fn is_cycle_depleted(&self) -> bool {
        matches!(self, Self::BalanceWindowDepleted(_))
    }

    /// The `failureClass` for consumers of the four-class refusal vocabulary.
    pub const fn refusal_failure_class(&self) -> &'static str {
        self.class().refusal_failure_class()
    }

    /// Map a transport `failureClass` and its `retryAfterMs` into this
    /// vocabulary. Model overload and expired credentials are not exhaustion
    /// and map to `None`.
    pub fn from_refusal_failure_class(
        failure_class: &str,
        retry_after_ms: Option<u64>,
    ) -> Option<Self> {
        match failure_class {
            "quota_exhausted" => Some(Self::QuotaExhausted { retry_after_ms }),
            "rate_limited" => Some(Self::RateLimited {
                retry_after_ms,
                resets_at: None,
            }),
            _ => None,
        }
    }

    /// Structural validation of the variant's own fields.
    pub fn validate(&self) -> Result<(), UsageFailure> {
        match self {
            Self::QuotaExhausted { .. } => Ok(()),
            Self::RateLimited { resets_at, .. } => validate_resets_at(resets_at.as_deref()),
            Self::BalanceWindowDepleted(cycle) => cycle.validate(),
        }
    }
}

fn validate_resets_at(resets_at: Option<&str>) -> Result<(), UsageFailure> {
    // Nested rather than a let-chain: see `DepletionWindow::validate`.
    if let Some(resets_at) = resets_at {
        if resets_at.is_empty() || resets_at.len() > MAX_RESET_BYTES {
            return Err(
                crate::failure::refusal("exhaustion_signal_invalid", STAGE).with_field("resetsAt")
            );
        }
    }
    Ok(())
}

impl Serialize for ExhaustionSignal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        map.serialize_entry("failureClass", self.class().wire())?;
        if let Some(retry_after_ms) = self.retry_after_ms() {
            map.serialize_entry("retryAfterMs", &retry_after_ms)?;
        }
        if let Some(resets_at) = self.resets_at() {
            map.serialize_entry("resetsAt", resets_at)?;
        }
        if let Some(window) = self.window() {
            map.serialize_entry("window", window.id())?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for ExhaustionSignal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            failure_class: String,
            #[serde(default)]
            retry_after_ms: Option<u64>,
            #[serde(default)]
            resets_at: Option<String>,
            #[serde(default)]
            window: Option<String>,
        }

        let wire = Wire::deserialize(deserializer)?;
        let class = ExhaustionClass::parse(&wire.failure_class).ok_or_else(|| {
            D::Error::custom(format_args!(
                "unknown exhaustion class {:?}",
                wire.failure_class
            ))
        })?;
        let window = match wire.window {
            Some(label) => Some(DepletionWindow::parse(&label).ok_or_else(|| {
                D::Error::custom(format_args!("unknown depletion window {label:?}"))
            })?),
            None => None,
        };
        let signal = match class {
            ExhaustionClass::QuotaExhausted => {
                if window.is_some() {
                    return Err(D::Error::custom(
                        "a quota exhaustion does not carry a depletion window",
                    ));
                }
                Self::QuotaExhausted {
                    retry_after_ms: wire.retry_after_ms,
                }
            }
            ExhaustionClass::RateLimited => {
                if window.is_some() {
                    return Err(D::Error::custom(
                        "a transient rate limit does not carry a depletion window",
                    ));
                }
                Self::RateLimited {
                    retry_after_ms: wire.retry_after_ms,
                    resets_at: wire.resets_at,
                }
            }
            ExhaustionClass::BalanceWindowDepleted => {
                if wire.retry_after_ms.is_some() {
                    return Err(D::Error::custom(
                        "a depleted cycle carries a reset instant, not a retry delay",
                    ));
                }
                let window = window.ok_or_else(|| {
                    D::Error::custom("a depleted cycle requires a depletion window")
                })?;
                Self::BalanceWindowDepleted(BalanceWindowDepleted::new(window, wire.resets_at))
            }
        };
        signal.validate().map_err(D::Error::custom)?;
        Ok(signal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_shared_class_spellings_are_one_contract() {
        for (class, wire, refusal) in [
            (
                ExhaustionClass::QuotaExhausted,
                "quota_exhausted",
                "quota_exhausted",
            ),
            (ExhaustionClass::RateLimited, "rate_limited", "rate_limited"),
            (
                ExhaustionClass::BalanceWindowDepleted,
                "balance_window_depleted",
                "quota_exhausted",
            ),
        ] {
            assert_eq!(class.wire(), wire);
            assert_eq!(class.refusal_failure_class(), refusal);
            assert_eq!(ExhaustionClass::parse(wire), Some(class));
            assert_eq!(
                serde_json::to_string(&class).expect("serialize"),
                format!("\"{wire}\"")
            );
        }
        assert!(ExhaustionClass::parse("model_overloaded").is_none());
        assert!(serde_json::from_str::<ExhaustionClass>("\"correct_request\"").is_err());
    }

    #[test]
    fn transport_refusals_map_into_the_exhaustion_vocabulary() {
        let quota = ExhaustionSignal::from_refusal_failure_class("quota_exhausted", Some(1_500))
            .expect("quota is exhaustion");
        assert_eq!(quota.class(), ExhaustionClass::QuotaExhausted);
        assert_eq!(quota.retry_after_ms(), Some(1_500));
        assert_eq!(quota.refusal_failure_class(), "quota_exhausted");
        assert!(!quota.is_transient());
        assert!(!quota.is_cycle_depleted());

        let rate = ExhaustionSignal::from_refusal_failure_class("rate_limited", Some(2_500))
            .expect("a rate limit is exhaustion");
        assert_eq!(rate.class(), ExhaustionClass::RateLimited);
        assert_eq!(rate.retry_after_ms(), Some(2_500));
        assert!(rate.is_transient());
        assert!(!rate.is_cycle_depleted());
        assert_eq!(rate.recovery(), RecoveryAction::RetryAfterRecovery);

        for class in ["model_overloaded", "auth_expired", "not_a_class"] {
            assert_eq!(
                ExhaustionSignal::from_refusal_failure_class(class, None),
                None
            );
        }
    }

    #[test]
    fn a_transient_limit_is_not_a_depleted_cycle() {
        let transient = ExhaustionSignal::rate_limited(Some(2_000));
        assert!(transient.validate().is_ok());
        assert!(transient.is_transient());
        assert!(!transient.is_cycle_depleted());
        assert_eq!(transient.window(), None, "a bucket is not a cycle");
        assert_eq!(transient.recovery(), RecoveryAction::RetryAfterRecovery);

        let cycle = ExhaustionSignal::balance_window_depleted(
            DepletionWindow::Weekly,
            Some("2026-11-22T00:00:00Z".to_owned()),
        );
        assert!(cycle.validate().is_ok());
        assert!(cycle.is_cycle_depleted());
        assert!(!cycle.is_transient());
        assert_eq!(cycle.window(), Some(&DepletionWindow::Weekly));
        assert_eq!(cycle.resets_at(), Some("2026-11-22T00:00:00Z"));
        assert_eq!(cycle.retry_after_ms(), None);
        assert_eq!(cycle.recovery(), RecoveryAction::ReconcileBeforeRetry);
        assert_eq!(cycle.refusal_failure_class(), "quota_exhausted");

        // The two variants do not share a field bag: a transient signal has
        // no window and a cycle has no retry delay, so neither can be
        // relabelled into the other by setting a field.
        let transient_with_reset = ExhaustionSignal::RateLimited {
            retry_after_ms: None,
            resets_at: Some("2026-11-21T00:00:05Z".to_owned()),
        };
        assert!(
            transient_with_reset.validate().is_ok(),
            "a transparent bucket reset is not a cycle"
        );
        assert_eq!(transient_with_reset.window(), None);
        assert_eq!(
            ExhaustionSignal::BalanceWindowDepleted(BalanceWindowDepleted::new(
                DepletionWindow::Monthly,
                None
            ))
            .retry_after_ms(),
            None
        );
    }

    #[test]
    fn a_depleted_cycle_names_its_window_and_may_omit_the_reset() {
        let bare = BalanceWindowDepleted::new(DepletionWindow::Custom("promo".to_owned()), None);
        assert_eq!(
            bare.validate()
                .expect_err("a custom window is namespaced")
                .field
                .as_deref(),
            Some("window")
        );
        let namespaced = BalanceWindowDepleted::new(
            DepletionWindow::Custom("example.provider/promo".to_owned()),
            None,
        );
        assert!(namespaced.validate().is_ok());
        assert_eq!(
            ExhaustionSignal::BalanceWindowDepleted(namespaced).refusal_failure_class(),
            "quota_exhausted"
        );

        let long_reset = BalanceWindowDepleted::new(
            DepletionWindow::Weekly,
            Some("x".repeat(MAX_RESET_BYTES + 1)),
        );
        assert_eq!(
            long_reset
                .validate()
                .expect_err("bounded reset text")
                .field
                .as_deref(),
            Some("resetsAt")
        );
    }

    #[test]
    fn the_wire_shape_uses_the_shared_refusal_field_names() {
        let cycle = ExhaustionSignal::balance_window_depleted(
            DepletionWindow::Weekly,
            Some("2026-11-22T00:00:00Z".to_owned()),
        );
        assert_eq!(
            serde_json::to_value(&cycle).expect("serialize"),
            json!({
                "failureClass": "balance_window_depleted",
                "resetsAt": "2026-11-22T00:00:00Z",
                "window": "weekly"
            })
        );
        let back: ExhaustionSignal =
            serde_json::from_value(serde_json::to_value(&cycle).expect("serialize"))
                .expect("round trip");
        assert_eq!(back, cycle);

        let rate = ExhaustionSignal::RateLimited {
            retry_after_ms: Some(2_500),
            resets_at: Some("2026-11-21T00:00:05Z".to_owned()),
        };
        assert_eq!(
            serde_json::to_value(&rate).expect("serialize"),
            json!({
                "failureClass": "rate_limited",
                "retryAfterMs": 2_500,
                "resetsAt": "2026-11-21T00:00:05Z"
            })
        );

        // Deserialization rejects a peer that mixes the two shapes, even
        // though the typed constructors cannot produce one.
        assert!(
            serde_json::from_value::<ExhaustionSignal>(json!({
                "failureClass": "rate_limited",
                "window": "weekly"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ExhaustionSignal>(json!({
                "failureClass": "balance_window_depleted",
                "window": "weekly",
                "retryAfterMs": 10
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ExhaustionSignal>(json!({
                "failureClass": "balance_window_depleted"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<ExhaustionSignal>(json!({
                "failureClass": "unknown_class"
            }))
            .is_err()
        );
    }

    #[test]
    fn windows_round_trip_and_unknown_labels_stay_namespaced() {
        for window in [
            DepletionWindow::Session,
            DepletionWindow::Weekly,
            DepletionWindow::Monthly,
            DepletionWindow::Credit,
        ] {
            assert_eq!(DepletionWindow::parse(window.id()), Some(window.clone()));
            assert_eq!(
                serde_json::to_string(&window).expect("serialize"),
                format!("\"{}\"", window.id())
            );
        }
        let custom = DepletionWindow::Custom("example.provider/promo".to_owned());
        assert_eq!(DepletionWindow::parse(custom.id()), Some(custom));
        assert_eq!(DepletionWindow::parse("promo"), None);
        assert_eq!(DepletionWindow::parse(""), None);
    }
}
