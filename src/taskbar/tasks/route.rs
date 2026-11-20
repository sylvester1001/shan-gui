//! Decides whether a window action goes to the broker, to Win32 directly, or to the UAC fallback.
//!
//! UAC (`consent.exe`, SYSTEM) never uses the broker. The helper cannot drive it.

use super::action::WindowAction;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImmediateRoute {
    /// Ask the broker first. On failure, fall through to the direct call.
    BrokerFirst,
    Direct,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FallbackRoute {
    Broker,
    Uac,
    None,
}

pub fn immediate_route(is_uac: bool, needs_broker: bool, broker_available: bool) -> ImmediateRoute {
    if !is_uac && needs_broker && broker_available {
        ImmediateRoute::BrokerFirst
    } else {
        ImmediateRoute::Direct
    }
}

/// Checked ~180ms later, and only when the action has an expected state that was not reached.
pub fn fallback_route(is_uac: bool, broker_available: bool) -> FallbackRoute {
    if is_uac {
        FallbackRoute::Uac
    } else if broker_available {
        FallbackRoute::Broker
    } else {
        FallbackRoute::None
    }
}

pub fn has_fallback(action: WindowAction) -> bool {
    action.expected_state().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Step {
        BrokerSend,
        Direct,
        FallbackBroker,
        FallbackUac,
    }

    /// One snapshot of broker availability, and the direct call misses its expected state.
    fn simulate(
        is_uac: bool,
        needs_broker: bool,
        available: bool,
        send_ok: bool,
        has_expected: bool,
    ) -> Vec<Step> {
        let mut steps = Vec::new();
        if immediate_route(is_uac, needs_broker, available) == ImmediateRoute::BrokerFirst {
            steps.push(Step::BrokerSend);
            if send_ok {
                return steps;
            }
        }
        steps.push(Step::Direct);
        if !has_expected {
            return steps;
        }
        match fallback_route(is_uac, available) {
            FallbackRoute::Broker => steps.push(Step::FallbackBroker),
            FallbackRoute::Uac => steps.push(Step::FallbackUac),
            FallbackRoute::None => {}
        }
        steps
    }

    #[test]
    fn route_table_for_needs_available_and_send() {
        let direct = vec![Step::Direct];
        let direct_then_broker = vec![Step::Direct, Step::FallbackBroker];
        let broker_then_direct = vec![Step::BrokerSend, Step::Direct, Step::FallbackBroker];
        let broker_only = vec![Step::BrokerSend];

        let cases = [
            (false, false, false, direct.clone()),
            (false, false, true, direct.clone()),
            (false, true, false, direct_then_broker.clone()),
            (false, true, true, direct_then_broker),
            (true, false, false, direct.clone()),
            (true, false, true, direct),
            (true, true, false, broker_then_direct),
            (true, true, true, broker_only),
        ];
        for (needs_broker, available, send_ok, expected) in cases {
            assert_eq!(
                simulate(false, needs_broker, available, send_ok, true),
                expected,
                "needs={needs_broker} available={available} send_ok={send_ok}"
            );
        }
    }

    #[test]
    fn uac_never_uses_the_broker() {
        assert_eq!(
            simulate(true, true, true, true, true),
            vec![Step::Direct, Step::FallbackUac]
        );
    }

    #[test]
    fn actions_without_an_expected_state_skip_the_fallback() {
        assert_eq!(
            simulate(false, false, true, true, false),
            vec![Step::Direct]
        );
        assert!(!has_fallback(WindowAction::Close));
        assert!(!has_fallback(WindowAction::Maximize));
        assert!(has_fallback(WindowAction::Activate));
        assert!(has_fallback(WindowAction::Minimize));
    }
}
