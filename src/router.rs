//! Session choice for one message. Pure; see `docs/architecture.md#routing`.

use std::cmp::Ordering;

use time::OffsetDateTime;
use uuid::Uuid;

use crate::health::Assessment;

#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: Uuid,
    pub assessment: Assessment,
    pub sent_last_minute: i64,
    pub last_used_at: Option<OffsetDateTime>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Choice {
    /// The recipient's sticky session.
    Sticky(Uuid),
    /// The best-ranked eligible session.
    Best(Uuid),
}

impl Choice {
    pub fn session_id(self) -> Uuid {
        match self {
            Choice::Sticky(id) | Choice::Best(id) => id,
        }
    }
}

/// Picks the sticky session when it is an eligible candidate, else the best-ranked eligible one.
pub fn choose(candidates: &[Candidate], sticky: Option<Uuid>) -> Option<Choice> {
    if let Some(sticky) = sticky
        && candidates
            .iter()
            .any(|c| c.id == sticky && c.assessment.eligible)
    {
        return Some(Choice::Sticky(sticky));
    }
    candidates
        .iter()
        .filter(|c| c.assessment.eligible)
        .min_by(|a, b| rank(a, b))
        .map(|c| Choice::Best(c.id))
}

/// Better first: higher score, fewer sends in the last minute, used least recently (never used
/// first), lowest id. Total, so the choice is deterministic.
fn rank(a: &Candidate, b: &Candidate) -> Ordering {
    b.assessment
        .score
        .cmp(&a.assessment.score)
        .then(a.sent_last_minute.cmp(&b.sent_last_minute))
        .then(a.last_used_at.cmp(&b.last_used_at))
        .then(a.id.cmp(&b.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    fn id(n: u128) -> Uuid {
        Uuid::from_u128(n)
    }

    fn cand(n: u128, score: u8) -> Candidate {
        Candidate {
            id: id(n),
            assessment: Assessment {
                eligible: score > 0,
                score,
                reasons: if score > 0 {
                    vec![]
                } else {
                    vec!["stale".into()]
                },
            },
            sent_last_minute: 0,
            last_used_at: None,
        }
    }

    #[test]
    fn empty_or_all_ineligible_gives_none() {
        assert_eq!(choose(&[], None), None);
        assert_eq!(choose(&[cand(1, 0), cand(2, 0)], Some(id(1))), None);
    }

    #[test]
    fn highest_score_wins() {
        let c = [cand(1, 50), cand(2, 90), cand(3, 70)];
        assert_eq!(choose(&c, None), Some(Choice::Best(id(2))));
    }

    #[test]
    fn sticky_wins_when_eligible_even_with_lower_score() {
        let c = [cand(1, 10), cand(2, 100)];
        assert_eq!(choose(&c, Some(id(1))), Some(Choice::Sticky(id(1))));
    }

    #[test]
    fn ineligible_or_unknown_sticky_falls_back() {
        let c = [cand(1, 0), cand(2, 80)];
        assert_eq!(choose(&c, Some(id(1))), Some(Choice::Best(id(2))));
        assert_eq!(choose(&c, Some(id(9))), Some(Choice::Best(id(2))));
    }

    #[test]
    fn ties_break_on_load_then_recency_then_id() {
        let mut a = cand(1, 80);
        let mut b = cand(2, 80);
        a.sent_last_minute = 3;
        b.sent_last_minute = 1;
        assert_eq!(
            choose(&[a.clone(), b.clone()], None),
            Some(Choice::Best(id(2)))
        );

        a.sent_last_minute = 1;
        a.last_used_at = Some(datetime!(2026-11-28 10:00 UTC));
        b.last_used_at = Some(datetime!(2026-11-28 11:00 UTC));
        assert_eq!(
            choose(&[a.clone(), b.clone()], None),
            Some(Choice::Best(id(1)))
        );

        b.last_used_at = None; // never used goes first
        assert_eq!(
            choose(&[a.clone(), b.clone()], None),
            Some(Choice::Best(id(2)))
        );

        a.last_used_at = None;
        assert_eq!(choose(&[b, a], None), Some(Choice::Best(id(1))));
    }
}
