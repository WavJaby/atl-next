// SPDX-License-Identifier: AGPL-3.0-or-later
//! WindowManager's order of one Task's windows, bottom to top, and each window's touchable region: what the composer layers and the input dispatcher targets by (tasks.rs publishes them).
//! Order (WindowManagerService / DisplayArea tree): type layers (WindowManagerPolicy.getWindowLayerFromTypeLw: application 2, toast 7, application overlay 11), then the activities in Task order
//! (their tokens'), then within a token the base application window at the bottom (ActivityRecord.addWindow, ActivityRecord.java:4402) and the rest in add order. A sub-window belongs to its parent
//! window, not to the order of adds: below it for a negative sublayer (WindowManagerPolicy.getSubWindowLayerFromTypeLw: media -2, media overlay -1), above it otherwise (panel and attached dialog 1,
//! sub-panel 2, above-sub-panel 3). A sub-window whose parent is gone is left out.

/// WindowManager.LayoutParams.TYPE_BASE_APPLICATION.
const TYPE_BASE_APPLICATION: i32 = 1;
const FLAG_NOT_FOCUSABLE: i32 = 0x8;
const FLAG_NOT_TOUCH_MODAL: i32 = 0x20;

/// The layer of a top-level window's type; only the types an app can add here differ from an application window's.
fn type_layer(kind: i32) -> i32 {
    match kind {
        2005 => 7,
        2038 => 11,
        _ => 2,
    }
}

/// A sub-window type's layer relative to its parent; None: not a sub-window type.
fn sublayer(kind: i32) -> Option<i32> {
    match kind {
        1000 | 1003 => Some(1),
        1001 => Some(-2),
        1002 => Some(2),
        1004 => Some(-1),
        1005 => Some(3),
        1006..=1999 => Some(0),
        _ => None,
    }
}

/// The indices of `windows`, each `(client, token, LayoutParams type)` in add order, bottom to top. `tokens`: the Task's window tokens, the lowest activity's first; a sub-window's token is its
/// parent's client.
pub fn bottom_to_top<C: PartialEq>(tokens: &[C], windows: &[(&C, &C, i32)]) -> Vec<usize> {
    let mut top: Vec<usize> = (0..windows.len())
        .filter(|&i| sublayer(windows[i].2).is_none())
        .collect();
    top.sort_by_key(|&i| {
        let (_, token, kind) = windows[i];
        let activity = tokens.iter().position(|t| t == token).unwrap_or(usize::MAX);
        (type_layer(kind), activity, kind != TYPE_BASE_APPLICATION, i)
    });
    let mut out = Vec::with_capacity(windows.len());
    for parent in top {
        let mut children: Vec<(i32, usize)> = windows
            .iter()
            .enumerate()
            .filter(|(_, (_, token, _))| *token == windows[parent].0)
            .filter_map(|(i, w)| sublayer(w.2).map(|layer| (layer, i)))
            .collect();
        children.sort_unstable();
        let split = children.partition_point(|&(layer, _)| layer < 0);
        out.extend(children[..split].iter().map(|&(_, i)| i));
        out.push(parent);
        out.extend(children[split..].iter().map(|&(_, i)| i));
    }
    out
}

/// What a window said of its touchable region (IWindowSession.setInsets' touchableInsets; clearTouchableRegion returns to the frame).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Touchable {
    /// TOUCHABLE_INSETS_FRAME
    #[default]
    Frame,
    /// TOUCHABLE_INSETS_CONTENT / _VISIBLE: the frame less these insets (left, top, right, bottom)
    Insets([i32; 4]),
    /// TOUCHABLE_INSETS_REGION: rects from the frame's origin
    Region(Vec<[i32; 4]>),
}

impl Touchable {
    /// The rects, from the frame's origin, that take the frame's place; None: the whole frame. A touch modal window (LayoutParams.isModal: neither NOT_FOCUSABLE nor NOT_TOUCH_MODAL) keeps its
    /// outside region and only a given region cuts into its frame (WindowState.getSurfaceTouchableRegion).
    pub fn rects(&self, frame: [i32; 4], flags: i32) -> Option<Vec<[i32; 4]>> {
        match self {
            Touchable::Frame => None,
            Touchable::Insets([left, top, right, bottom]) => {
                let modal = flags & (FLAG_NOT_FOCUSABLE | FLAG_NOT_TOUCH_MODAL) == 0;
                (!modal).then(|| {
                    vec![[
                        *left,
                        *top,
                        frame[2] - frame[0] - right,
                        frame[3] - frame[1] - bottom,
                    ]]
                })
            }
            Touchable::Region(rects) => Some(rects.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(client, token, type)`: activities A = 100 below B = 200.
    fn order(windows: &[(i32, i32, i32)]) -> Vec<i32> {
        let tokens = [100, 200];
        let refs: Vec<(&i32, &i32, i32)> = windows.iter().map(|(c, t, k)| (c, t, *k)).collect();
        bottom_to_top(&tokens, &refs)
            .into_iter()
            .map(|i| windows[i].0)
            .collect()
    }

    #[test]
    fn a_base_window_stays_below_its_activitys_other_windows() {
        // a dialog shown in onCreate, then the activity's own window
        assert_eq!(order(&[(1, 100, 2), (2, 100, 1)]), [2, 1]);
    }

    #[test]
    fn a_lower_activitys_dialog_stays_below_the_activity_above() {
        assert_eq!(order(&[(1, 200, 1), (2, 100, 2), (3, 100, 1)]), [3, 2, 1]);
    }

    #[test]
    fn a_sub_window_stays_with_its_parent() {
        // base 1, dialog 2, then a panel of the base and a media window of the dialog
        let windows = [(1, 100, 1), (2, 100, 2), (3, 1, 1002), (4, 2, 1001)];
        assert_eq!(order(&windows), [1, 3, 4, 2]);
        // sublayers order one parent's children: media below it, panel 1 under sub-panel 2 above it
        let windows = [(1, 100, 1), (3, 1, 1002), (4, 1, 1000), (5, 1, 1001)];
        assert_eq!(order(&windows), [5, 1, 4, 3]);
        // a parent that is gone takes its sub-window out
        assert_eq!(order(&[(1, 100, 1), (3, 9, 1002)]), [1]);
    }

    #[test]
    fn a_toast_is_above_every_activity() {
        assert_eq!(order(&[(1, 100, 2005), (2, 200, 1)]), [2, 1]);
    }

    #[test]
    fn a_modal_window_ignores_insets_and_keeps_a_region() {
        let frame = [10, 20, 110, 70];
        let insets = Touchable::Insets([1, 2, 3, 4]);
        assert_eq!(insets.rects(frame, 0), None);
        // 100 x 50 less the insets
        assert_eq!(
            insets.rects(frame, FLAG_NOT_TOUCH_MODAL),
            Some(vec![[1, 2, 97, 46]])
        );
        let region = Touchable::Region(vec![[0, 0, 1, 1]]);
        assert_eq!(region.rects(frame, 0), Some(vec![[0, 0, 1, 1]]));
        assert_eq!(Touchable::Frame.rects(frame, 0), None);
    }
}
