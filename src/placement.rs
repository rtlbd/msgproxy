//! Placement: which node a new session goes on.
//!
//! The node with the fewest sessions among those that can take one: in use (not disabled),
//! answering (circuit closed) and below its capacity. Ties go to the name that sorts first, so
//! the choice is the same on every instance.

/// What placement knows about a node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeLoad {
    pub name: String,
    /// Sessions that exist on the node, whoever uses them.
    pub sessions: i64,
    /// Sessions the node should hold at most.
    pub max_sessions: Option<i64>,
    /// Enabled, and its circuit closed.
    pub usable: bool,
}

impl NodeLoad {
    /// Whether one more session fits.
    pub fn has_room(&self) -> bool {
        self.max_sessions.is_none_or(|max| self.sessions < max)
    }
}

/// The node for one more session, if any can take it.
pub fn place(nodes: &[NodeLoad]) -> Option<&NodeLoad> {
    nodes
        .iter()
        .filter(|n| n.usable && n.has_room())
        .min_by(|a, b| a.sessions.cmp(&b.sessions).then(a.name.cmp(&b.name)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(name: &str, sessions: i64, max: Option<i64>, usable: bool) -> NodeLoad {
        NodeLoad {
            name: name.into(),
            sessions,
            max_sessions: max,
            usable,
        }
    }

    fn placed(nodes: &[NodeLoad]) -> Option<&str> {
        place(nodes).map(|n| n.name.as_str())
    }

    #[test]
    fn the_least_loaded_node_gets_the_session() {
        let nodes = [
            node("a", 7, None, true),
            node("b", 3, None, true),
            node("c", 5, None, true),
        ];
        assert_eq!(placed(&nodes), Some("b"));
        assert_eq!(placed(&[]), None);
    }

    #[test]
    fn ties_go_to_the_first_name_whatever_the_order() {
        let mut nodes = vec![node("node-2", 4, None, true), node("node-1", 4, None, true)];
        assert_eq!(placed(&nodes), Some("node-1"));
        nodes.reverse();
        assert_eq!(placed(&nodes), Some("node-1"));
    }

    #[test]
    fn full_disabled_and_failing_nodes_are_passed_over() {
        let nodes = [
            node("empty-but-down", 0, None, false),
            node("full", 2, Some(2), true),
            node("over", 9, Some(5), true),
            node("room", 6, Some(10), true),
            node("busy", 8, None, true),
        ];
        assert_eq!(placed(&nodes), Some("room"));
        // Nothing can take it: no node, rather than an overfull or a failing one.
        assert_eq!(placed(&nodes[..3]), None);
        assert!(node("x", 0, Some(1), true).has_room());
        assert!(!node("x", 1, Some(1), true).has_room());
        assert!(node("x", 1_000_000, None, true).has_room());
    }
}
