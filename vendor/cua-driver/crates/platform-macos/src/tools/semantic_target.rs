//! Live semantic `{ match_label, match_role }` AX selector resolution with
//! automatic `AXScrollToVisible` reveal when the matched element sits outside
//! the window viewport.

use crate::ax::bindings::{element_screen_rect, perform_action, AXUIElementRef};
use crate::ax::snapshot::RetainedElement;
use crate::ax::tree::{walk_tree_bounded, AXNode};
use crate::ax::WindowScope;
use crate::windows::WindowBounds;

const SEMANTIC_WALK_MAX_ELEMENTS: usize = 10_000;
const SEMANTIC_WALK_MAX_DEPTH: usize = 25;
const SCROLL_SETTLE_MS: u64 = 150;

#[derive(Clone)]
pub struct ResolvedSemanticTarget {
    pub element: RetainedElement,
    pub element_index: usize,
    pub scrolled_to_visible: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticResolveError {
    EmptySelector,
    WindowUnresolved(String),
    NotFound {
        selector_desc: String,
        near_misses: Vec<String>,
    },
    Ambiguous {
        selector_desc: String,
        candidates: Vec<String>,
    },
}

impl std::fmt::Display for SemanticResolveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptySelector => f.write_str("provide match_label and/or match_role"),
            Self::WindowUnresolved(reason) => write!(f, "{reason}"),
            Self::NotFound {
                selector_desc,
                near_misses,
            } => {
                if near_misses.is_empty() {
                    write!(f, "no actionable AX element matched {selector_desc}")
                } else {
                    write!(
                        f,
                        "no actionable AX element matched {selector_desc}; nearby elements: {}",
                        near_misses.join("; ")
                    )
                }
            }
            Self::Ambiguous {
                selector_desc,
                candidates,
            } => write!(
                f,
                "{} actionable AX elements matched {selector_desc}; refine match_label or match_role ({})",
                candidates.len(),
                candidates.join("; ")
            ),
        }
    }
}

pub fn normalize_role_family(raw: &str) -> String {
    let folded: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    let stripped = folded.strip_prefix("ax").unwrap_or(&folded);
    match stripped {
        "button" | "pushbutton" => "button",
        "textfield" | "textarea" | "textbox" | "edit" | "searchfield" | "input" => "textfield",
        "checkbox" | "checkbutton" => "checkbox",
        "radiobutton" | "radio" => "radiobutton",
        "popupbutton" | "combobox" | "dropdown" | "select" => "popupbutton",
        "menuitem" | "menubaritem" => "menuitem",
        "menu" => "menu",
        "link" | "hyperlink" => "link",
        "tab" | "tabbutton" | "radiotab" => "tab",
        "row" | "listitem" | "cell" | "outlineitem" => "row",
        "slider" => "slider",
        "switch" | "toggle" => "switch",
        other => other,
    }
    .to_owned()
}

pub fn role_matches(wanted: &str, actual: &str) -> bool {
    let w_trim = wanted.trim();
    if w_trim.is_empty() {
        return true;
    }
    if w_trim.eq_ignore_ascii_case(actual.trim()) {
        return true;
    }
    normalize_role_family(w_trim) == normalize_role_family(actual)
}

#[derive(Debug, Clone)]
pub struct CandidateFields {
    pub index: usize,
    pub role: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub value: Option<String>,
    pub identifier: Option<String>,
}

impl CandidateFields {
    pub fn primary_label(&self) -> String {
        self.title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.description.as_deref().filter(|s| !s.trim().is_empty()))
            .or_else(|| self.value.as_deref().filter(|s| !s.trim().is_empty()))
            .or_else(|| self.identifier.as_deref().filter(|s| !s.trim().is_empty()))
            .unwrap_or("")
            .trim()
            .to_owned()
    }

    fn all_texts(&self) -> impl Iterator<Item = &str> {
        [
            self.title.as_deref(),
            self.description.as_deref(),
            self.value.as_deref(),
            self.identifier.as_deref(),
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    }

    fn summary(&self) -> String {
        let lbl = self.primary_label();
        if lbl.is_empty() {
            format!("[{}] {}", self.index, self.role)
        } else {
            format!("[{}] {} \"{lbl}\"", self.index, self.role)
        }
    }
}

/// Pure candidate matcher: exact case-insensitive title/label/value match wins
/// over substring match; multiple ties produce `SemanticResolveError::Ambiguous`.
pub fn select_semantic_candidate(
    candidates: &[CandidateFields],
    match_label: Option<&str>,
    match_role: Option<&str>,
) -> Result<usize, SemanticResolveError> {
    let label_needle = match_label.map(str::trim).filter(|s| !s.is_empty());
    let role_needle = match_role.map(str::trim).filter(|s| !s.is_empty());
    if label_needle.is_none() && role_needle.is_none() {
        return Err(SemanticResolveError::EmptySelector);
    }

    let selector_desc = match (role_needle, label_needle) {
        (Some(r), Some(l)) => format!("match_role=\"{r}\" match_label=\"{l}\""),
        (None, Some(l)) => format!("match_label=\"{l}\""),
        (Some(r), None) => format!("match_role=\"{r}\""),
        (None, None) => unreachable!(),
    };

    let role_filtered: Vec<&CandidateFields> = candidates
        .iter()
        .filter(|c| role_needle.is_none_or(|r| role_matches(r, &c.role)))
        .collect();

    let Some(wanted_label) = label_needle else {
        return match role_filtered.as_slice() {
            [] => Err(SemanticResolveError::NotFound {
                selector_desc,
                near_misses: candidates
                    .iter()
                    .take(5)
                    .map(CandidateFields::summary)
                    .collect(),
            }),
            [only] => Ok(only.index),
            many => Err(SemanticResolveError::Ambiguous {
                selector_desc,
                candidates: many.iter().take(6).map(|c| c.summary()).collect(),
            }),
        };
    };

    let wanted_lower = wanted_label.to_lowercase();

    let exact: Vec<&CandidateFields> = role_filtered
        .iter()
        .copied()
        .filter(|c| c.all_texts().any(|t| t.to_lowercase() == wanted_lower))
        .collect();

    if exact.len() == 1 {
        return Ok(exact[0].index);
    }
    if exact.len() > 1 {
        // Break ties when one candidate matches AXTitle specifically and others only match value/identifier.
        let title_exact: Vec<&CandidateFields> = exact
            .iter()
            .copied()
            .filter(|c| {
                c.title
                    .as_deref()
                    .is_some_and(|t| t.trim().to_lowercase() == wanted_lower)
            })
            .collect();
        if title_exact.len() == 1 {
            return Ok(title_exact[0].index);
        }
        return Err(SemanticResolveError::Ambiguous {
            selector_desc,
            candidates: exact.iter().take(6).map(|c| c.summary()).collect(),
        });
    }

    let substring: Vec<&CandidateFields> = role_filtered
        .iter()
        .copied()
        .filter(|c| {
            c.all_texts()
                .any(|t| t.to_lowercase().contains(&wanted_lower))
        })
        .collect();

    match substring.as_slice() {
        [] => Err(SemanticResolveError::NotFound {
            selector_desc,
            near_misses: role_filtered.iter().take(5).map(|c| c.summary()).collect(),
        }),
        [only] => Ok(only.index),
        many => Err(SemanticResolveError::Ambiguous {
            selector_desc,
            candidates: many.iter().take(6).map(|c| c.summary()).collect(),
        }),
    }
}

/// Whether `element_frame` (`[x, y, w, h]` in screen points) is off-viewport or
/// clamped as a `<= 1.5pt` virtualized sliver relative to `window_bounds`.
pub fn frame_needs_scroll_to_visible(
    element_frame: Option<[f64; 4]>,
    window_bounds: Option<&WindowBounds>,
) -> bool {
    let Some([ex, ey, ew, eh]) = element_frame else {
        return true;
    };
    if ew <= 1.5 || eh <= 1.5 {
        return true;
    }
    let Some(wb) = window_bounds else {
        return false;
    };
    if wb.width <= 0.0 || wb.height <= 0.0 {
        return false;
    }
    let cx = ex + ew * 0.5;
    let cy = ey + eh * 0.5;
    let inside_x = cx >= wb.x + 1.0 && cx <= wb.x + wb.width - 1.0;
    let inside_y = cy >= wb.y + 1.0 && cy <= wb.y + wb.height - 1.0;
    !(inside_x && inside_y)
}

fn candidate_from_node(node: &AXNode) -> Option<CandidateFields> {
    let index = node.element_index?;
    Some(CandidateFields {
        index,
        role: node.role.clone(),
        title: node.title.clone(),
        description: node.description.clone(),
        value: node.value_state.clone().or_else(|| node.value.clone()),
        identifier: node.identifier.clone(),
    })
}

/// Walk `(pid, window_id)`, resolve `{ match_label, match_role }` to a single
/// live `AXUIElementRef`, and run `AXScrollToVisible` + `150ms` settle if the
/// target element is off-viewport.
pub fn resolve_and_scroll_semantic_target(
    pid: i32,
    window_id: u32,
    match_label: Option<&str>,
    match_role: Option<&str>,
) -> Result<ResolvedSemanticTarget, SemanticResolveError> {
    let walk = walk_tree_bounded(
        pid,
        Some(window_id),
        None,
        SEMANTIC_WALK_MAX_ELEMENTS,
        SEMANTIC_WALK_MAX_DEPTH,
    );
    // Ensure we always drop retained pointers in `walk.nodes` via `AxSnapshot`
    // after retaining the winning element.
    let snapshot_guard = crate::ax::snapshot::AxSnapshot::from_nodes(&walk.nodes);

    if let Some(scope) = &walk.window_scope {
        if !matches!(scope, WindowScope::Matched) {
            return Err(SemanticResolveError::WindowUnresolved(format!(
                "window_id {window_id} could not be resolved for semantic matching ({scope:?})"
            )));
        }
    }

    let candidates: Vec<CandidateFields> =
        walk.nodes.iter().filter_map(candidate_from_node).collect();
    let winning_index = select_semantic_candidate(&candidates, match_label, match_role)?;
    let node = walk
        .nodes
        .iter()
        .find(|n| n.element_index == Some(winning_index))
        .ok_or_else(|| SemanticResolveError::NotFound {
            selector_desc: "resolved index".into(),
            near_misses: Vec::new(),
        })?;
    let is_popup_role = matches!(node.role.as_str(), "AXMenu" | "AXMenuItem" | "AXPopover");
    let retained = unsafe { RetainedElement::retain(node.element_ptr) };
    drop(snapshot_guard);

    let win_bounds = crate::windows::window_bounds_by_id(window_id);
    let initial_rect =
        unsafe { element_screen_rect(retained.as_ptr() as AXUIElementRef) }.or(node.frame);
    let mut scrolled = false;
    if !is_popup_role && frame_needs_scroll_to_visible(initial_rect, win_bounds.as_ref()) {
        let _ = unsafe { perform_action(retained.as_ptr() as AXUIElementRef, "AXScrollToVisible") };
        std::thread::sleep(std::time::Duration::from_millis(SCROLL_SETTLE_MS));
        scrolled = true;
    }

    Ok(ResolvedSemanticTarget {
        element: retained,
        element_index: winning_index,
        scrolled_to_visible: scrolled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(index: usize, role: &str, title: Option<&str>, value: Option<&str>) -> CandidateFields {
        CandidateFields {
            index,
            role: role.into(),
            title: title.map(Into::into),
            description: None,
            value: value.map(Into::into),
            identifier: None,
        }
    }

    #[test]
    fn exact_case_insensitive_beats_substring_and_ambiguous_substrings_refuse() {
        let items = vec![
            cand(0, "AXButton", Some("Save As..."), None),
            cand(1, "AXButton", Some("Save"), None),
            cand(2, "AXTextField", Some("Save"), None),
        ];
        assert_eq!(
            select_semantic_candidate(&items, Some("save"), Some("button")).unwrap(),
            1
        );
        assert_eq!(
            select_semantic_candidate(&items, Some("save as"), Some("AXButton")).unwrap(),
            0
        );

        let dup = vec![
            cand(3, "AXMenuItem", Some("Export PDF"), None),
            cand(4, "AXMenuItem", Some("Export PNG"), None),
        ];
        assert!(matches!(
            select_semantic_candidate(&dup, Some("export"), Some("menuitem")),
            Err(SemanticResolveError::Ambiguous { .. })
        ));
    }

    #[test]
    fn detects_off_viewport_and_sliver_frames_for_auto_scroll() {
        let wb = WindowBounds {
            x: 100.0,
            y: 100.0,
            width: 500.0,
            height: 400.0,
        };
        assert!(!frame_needs_scroll_to_visible(
            Some([150.0, 200.0, 80.0, 28.0]),
            Some(&wb)
        ));
        assert!(frame_needs_scroll_to_visible(
            Some([150.0, 620.0, 80.0, 28.0]),
            Some(&wb)
        ));
        assert!(frame_needs_scroll_to_visible(
            Some([150.0, 499.0, 80.0, 1.0]),
            Some(&wb)
        ));
        assert!(frame_needs_scroll_to_visible(None, Some(&wb)));
    }
}
