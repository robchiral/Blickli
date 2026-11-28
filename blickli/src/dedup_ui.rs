//! Modal options dialog and interactive duplicate review window.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use blickli_core::messages::{folder_label, format_bytes};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSBackingStoreType, NSBezierPath, NSBox,
    NSBoxType, NSButton, NSColor, NSControlTextEditingDelegate, NSFont, NSFontAttributeName,
    NSForegroundColorAttributeName, NSGraphicsContext, NSImage, NSImageScaling, NSImageView,
    NSLineBreakMode, NSMutableParagraphStyle, NSParagraphStyleAttributeName, NSPopUpButton,
    NSScrollView, NSSegmentStyle, NSSegmentSwitchTracking, NSSegmentedControl, NSStringDrawing,
    NSTableCellView, NSTableColumn, NSTableColumnResizingOptions, NSTableView,
    NSTableViewColumnAutoresizingStyle, NSTableViewDataSource, NSTableViewDelegate,
    NSTableViewSelectionHighlightStyle, NSTableViewStyle, NSTextAlignment, NSTextField, NSView,
    NSWindow, NSWindowCollectionBehavior, NSWindowDelegate, NSWindowStyleMask, NSWorkspace,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGContext, CGImage, CGInterpolationQuality};
use objc2_foundation::{
    ns_string, NSArray, NSDictionary, NSIndexSet, NSNotification, NSObject, NSObjectProtocol,
    NSRect, NSString, NSURL,
};

use crate::dedup::{self, DedupMode, DedupResult, DuplicateGroup, MatchKind, MODE_PRESETS};
use crate::info::{count_text, file_name};
use crate::{ns_image, AppDelegate};

// ---------------------------------------------------------------------------
// Start options dialog
// ---------------------------------------------------------------------------

type FileList = Vec<(PathBuf, u64)>;

pub struct FolderScope {
    pub root: PathBuf,
    pub initial_recursive: bool,
    pub preloaded: Option<FileList>,
}

pub enum DedupScope {
    Folder(FolderScope),
    Selection {
        paths: Vec<PathBuf>,
        folder: Option<FolderScope>,
    },
}

pub struct DedupScanRequest {
    pub mode: DedupMode,
    pub files: FileList,
    pub root: Option<PathBuf>,
}

struct OptionsInventory {
    selected: Option<FileList>,
    flat: RefCell<Option<FileList>>,
    recursive: RefCell<Option<FileList>>,
    folder_root: Option<PathBuf>,
}

impl OptionsInventory {
    fn split_preloaded(scope: &FolderScope) -> (Option<FileList>, Option<FileList>) {
        if scope.initial_recursive {
            (None, scope.preloaded.clone())
        } else {
            (scope.preloaded.clone(), None)
        }
    }

    fn from_scope(scope: &DedupScope) -> Self {
        match scope {
            DedupScope::Folder(folder) => {
                let (flat, recursive) = Self::split_preloaded(folder);
                let inv = Self {
                    selected: None,
                    flat: RefCell::new(flat),
                    recursive: RefCell::new(recursive),
                    folder_root: Some(folder.root.clone()),
                };
                inv.ensure_folder_loaded(folder.initial_recursive);
                inv
            }
            DedupScope::Selection { paths, folder } => {
                let selected = dedup::inspect_paths(paths);
                let (folder_root, flat, recursive) = match folder {
                    Some(folder) => {
                        let (fl, re) = Self::split_preloaded(folder);
                        (Some(folder.root.clone()), fl, re)
                    }
                    None => (None, None, None),
                };
                Self {
                    selected: Some(selected),
                    flat: RefCell::new(flat),
                    recursive: RefCell::new(recursive),
                    folder_root,
                }
            }
        }
    }

    fn ensure_folder_loaded(&self, recursive: bool) {
        let Some(root) = &self.folder_root else {
            return;
        };
        let slot = if recursive {
            &self.recursive
        } else {
            &self.flat
        };
        if slot.borrow().is_none() {
            let found = if recursive {
                dedup::collect_folder_images(root, true, crate::sidebar::is_package)
            } else if let Some(all) = self.recursive.borrow().as_ref() {
                all.iter()
                    .filter(|(p, _)| p.parent() == Some(root.as_path()))
                    .cloned()
                    .collect()
            } else {
                dedup::collect_folder_images(root, false, crate::sidebar::is_package)
            };
            *slot.borrow_mut() = Some(found);
        }
    }

    fn active_files(&self, use_selection: bool, recursive: bool) -> Vec<(PathBuf, u64)> {
        if use_selection {
            return self.selected.clone().unwrap_or_default();
        }
        self.ensure_folder_loaded(recursive);
        let slot = if recursive {
            &self.recursive
        } else {
            &self.flat
        };
        slot.borrow().clone().unwrap_or_default()
    }
}

struct OptionsDialogIvars {
    inventory: OnceCell<OptionsInventory>,
    use_selection: Cell<bool>,
    recursive: Cell<bool>,
    mode: Cell<DedupMode>,
    summary_label: OnceCell<Retained<NSTextField>>,
    scan_button: OnceCell<Retained<NSButton>>,
    scope_popup: OnceCell<Retained<NSPopUpButton>>,
    mode_popup: OnceCell<Retained<NSPopUpButton>>,
    subfolders_check: OnceCell<Retained<NSButton>>,
}

impl Default for OptionsDialogIvars {
    fn default() -> Self {
        Self {
            inventory: OnceCell::new(),
            use_selection: Cell::new(false),
            recursive: Cell::new(true),
            mode: Cell::new(DedupMode::default()),
            summary_label: OnceCell::new(),
            scan_button: OnceCell::new(),
            scope_popup: OnceCell::new(),
            mode_popup: OnceCell::new(),
            subfolders_check: OnceCell::new(),
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlickliDedupOptionsDialog"]
    #[ivars = OptionsDialogIvars]
    struct DedupOptionsController;

    unsafe impl NSObjectProtocol for DedupOptionsController {}

    impl DedupOptionsController {
        #[unsafe(method(scopeChanged:))]
        fn scope_changed(&self, _sender: Option<&AnyObject>) {
            if let Some(popup) = self.ivars().scope_popup.get() {
                let use_sel = popup.selectedTag() == 0;
                self.ivars().use_selection.set(use_sel);
                if let Some(check) = self.ivars().subfolders_check.get() {
                    check.setEnabled(!use_sel);
                }
            }
            self.refresh_summary();
        }

        #[unsafe(method(modeChanged:))]
        fn mode_changed(&self, _sender: Option<&AnyObject>) {
            if let Some(popup) = self.ivars().mode_popup.get() {
                self.ivars()
                    .mode
                    .set(DedupMode::from_tag(popup.selectedTag()));
            }
            self.refresh_summary();
        }

        #[unsafe(method(subfoldersToggled:))]
        fn subfolders_toggled(&self, _sender: Option<&AnyObject>) {
            if let Some(check) = self.ivars().subfolders_check.get() {
                self.ivars().recursive.set(check.state() != 0);
            }
            self.refresh_summary();
        }
    }
);

impl DedupOptionsController {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(OptionsDialogIvars::default());
        unsafe { msg_send![super(this), init] }
    }

    fn refresh_summary(&self) {
        let Some(inv) = self.ivars().inventory.get() else {
            return;
        };
        let use_sel = self.ivars().use_selection.get();
        let recursive = self.ivars().recursive.get();
        let files = inv.active_files(use_sel, recursive);
        let count = files.len();
        let bytes: u64 = files.iter().map(|&(_, s)| s).sum();

        let text = if count < 2 {
            "Need at least 2 images to check for duplicates.".to_owned()
        } else {
            format!(
                "{} images to scan ({} total).",
                count_text(count),
                format_bytes(bytes)
            )
        };
        if let Some(label) = self.ivars().summary_label.get() {
            label.setStringValue(&NSString::from_str(&text));
        }
        if let Some(button) = self.ivars().scan_button.get() {
            button.setEnabled(count >= 2);
        }
    }
}

/// Show the modal Find Duplicates options dialog.
/// Returns `Some(DedupScanRequest)` when confirmed.
pub fn run_options_dialog(
    mtm: MainThreadMarker,
    scope: &DedupScope,
    initial_mode: DedupMode,
) -> Option<DedupScanRequest> {
    const WIDTH: f64 = 400.0;
    const POPUP_W: f64 = 248.0;

    let controller = DedupOptionsController::new(mtm);
    let (has_selection_choice, initial_use_sel, initial_recursive, folder_root) = match scope {
        DedupScope::Folder(FolderScope {
            root,
            initial_recursive,
            ..
        }) => (false, false, *initial_recursive, Some(root.clone())),
        DedupScope::Selection { folder, .. } => match folder {
            Some(FolderScope {
                root,
                initial_recursive,
                ..
            }) => (true, true, *initial_recursive, Some(root.clone())),
            None => (false, true, false, None),
        },
    };
    let inv = OptionsInventory::from_scope(scope);
    let sel_count = inv.selected.as_ref().map_or(0, Vec::len);
    let _ = controller.ivars().inventory.set(inv);
    controller.ivars().use_selection.set(initial_use_sel);
    controller.ivars().recursive.set(initial_recursive);
    controller.ivars().mode.set(initial_mode);

    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    let title = match scope {
        DedupScope::Folder(FolderScope { root, .. }) => {
            format!("Find Duplicates in “{}”", folder_label(root))
        }
        DedupScope::Selection { .. } => "Find Duplicates".to_owned(),
    };
    alert.setMessageText(&NSString::from_str(&title));
    alert.setInformativeText(ns_string!(
        "Finds identical and near-identical images, pre-selecting the highest-quality copy to keep. Nothing is removed until you review and confirm; removed copies go to Trash (⌘Z to undo)."
    ));
    let scan_btn = alert.addButtonWithTitle(ns_string!("Scan"));
    alert.addButtonWithTitle(ns_string!("Cancel"));
    let _ = controller.ivars().scan_button.set(scan_btn);

    let has_folder = folder_root.is_some();
    let height =
        74.0 + if has_selection_choice { 32.0 } else { 0.0 } + if has_folder { 26.0 } else { 0.0 };
    let accessory = NSView::initWithFrame(
        NSView::alloc(mtm),
        NSRect::new(CGPoint::new(0.0, 0.0), CGSize::new(WIDTH, height)),
    );
    let rect = |x, y, w, h| NSRect::new(CGPoint::new(x, y), CGSize::new(w, h));
    let y = Cell::new(height);
    let row = |h: f64, gap: f64| {
        let top = y.get();
        y.set(top - h - gap);
        top - h
    };

    let summary = NSTextField::wrappingLabelWithString(ns_string!(""), mtm);
    summary.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.23)));
    summary.setTextColor(Some(&NSColor::labelColor()));
    summary.setFrame(rect(0.0, row(28.0, 8.0), WIDTH, 28.0));
    accessory.addSubview(&summary);
    let _ = controller.ivars().summary_label.set(summary);

    let make_popup = |caption: &str,
                      action: objc2::runtime::Sel,
                      entries: &[(&str, isize)],
                      selected_tag: isize|
     -> Retained<NSPopUpButton> {
        let top = row(26.0, 6.0);
        let label = NSTextField::labelWithString(&NSString::from_str(caption), mtm);
        label.setFrame(rect(0.0, top + 4.0, WIDTH - POPUP_W - 8.0, 18.0));
        accessory.addSubview(&label);

        let popup = NSPopUpButton::new(mtm);
        popup.setFrame(rect(WIDTH - POPUP_W, top, POPUP_W, 26.0));
        for &(title, tag) in entries {
            popup.addItemWithTitle(&NSString::from_str(title));
            if let Some(item) = popup.lastItem() {
                item.setTag(tag);
            }
        }
        popup.selectItemWithTag(selected_tag);
        unsafe {
            popup.setTarget(Some(&*controller));
            popup.setAction(Some(action));
        }
        accessory.addSubview(&popup);
        popup
    };

    if has_selection_choice {
        let sel_label = format!("Selected {} images", count_text(sel_count));
        let folder_caption = folder_root.as_deref().map_or_else(
            || "Current folder".to_owned(),
            |r| format!("Folder “{}”", folder_label(r)),
        );
        let popup = make_popup(
            "Scope",
            sel!(scopeChanged:),
            &[(sel_label.as_str(), 0), (folder_caption.as_str(), 1)],
            0,
        );
        let _ = controller.ivars().scope_popup.set(popup);
    }

    let mode_popup = make_popup(
        "Match mode",
        sel!(modeChanged:),
        &MODE_PRESETS,
        initial_mode.tag(),
    );
    let _ = controller.ivars().mode_popup.set(mode_popup);

    if has_folder {
        let check = unsafe {
            NSButton::checkboxWithTitle_target_action(
                ns_string!("Include subfolders"),
                Some(&*controller),
                Some(sel!(subfoldersToggled:)),
                mtm,
            )
        };
        check.setState(isize::from(initial_recursive));
        check.setEnabled(!initial_use_sel);
        check.sizeToFit();
        let top = row(22.0, 2.0);
        check.setFrame(rect(WIDTH - POPUP_W, top, check.frame().size.width, 22.0));
        accessory.addSubview(&check);
        let _ = controller.ivars().subfolders_check.set(check);
    }

    controller.refresh_summary();
    alert.setAccessoryView(Some(&accessory));

    if alert.runModal() != NSAlertFirstButtonReturn {
        return None;
    }

    let use_sel = controller.ivars().use_selection.get();
    let recursive = controller.ivars().recursive.get();
    let mode = controller.ivars().mode.get();
    let files = controller
        .ivars()
        .inventory
        .get()?
        .active_files(use_sel, recursive);
    if files.len() < 2 {
        return None;
    }
    let root = if use_sel { None } else { folder_root };
    Some(DedupScanRequest { mode, files, root })
}

// ---------------------------------------------------------------------------
// Visual Side-by-Side / Amplified Diff Comparison Canvas
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PreviewMode {
    #[default]
    SideBySide,
    Diff,
}

struct CompareSide {
    image: Option<CFRetained<CGImage>>,
    badge: String,
    badge_is_keep: bool,
    caption: String,
}

#[derive(Default)]
struct CanvasState {
    mode: PreviewMode,
    left: Option<CompareSide>,
    right: Option<CompareSide>,
    diff: Option<CFRetained<CGImage>>,
    diff_note: String,
}

struct CanvasIvars {
    state: RefCell<CanvasState>,
}

define_class!(
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlickliDedupCompareCanvas"]
    #[ivars = CanvasIvars]
    struct DedupCompareCanvas;

    impl DedupCompareCanvas {
        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            self.draw_canvas();
        }
    }
);

impl DedupCompareCanvas {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(CanvasIvars {
            state: RefCell::new(CanvasState::default()),
        });
        unsafe { msg_send![super(this), initWithFrame: frame] }
    }

    fn set_content(
        &self,
        mode: PreviewMode,
        left: Option<CompareSide>,
        right: Option<CompareSide>,
        diff: Option<CFRetained<CGImage>>,
        diff_note: String,
    ) {
        *self.ivars().state.borrow_mut() = CanvasState {
            mode,
            left,
            right,
            diff,
            diff_note,
        };
        self.setNeedsDisplay(true);
    }

    fn draw_canvas(&self) {
        let bounds = self.bounds();
        let bg = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bounds, 6.0, 6.0);
        NSColor::colorWithWhite_alpha(0.11, 1.0).setFill();
        bg.fill();

        let Some(ns_ctx) = NSGraphicsContext::currentContext() else {
            return;
        };
        let cg = ns_ctx.CGContext();
        let state = self.ivars().state.borrow();

        match state.mode {
            PreviewMode::SideBySide => {
                let gap = 2.0;
                let half_w = ((bounds.size.width - gap) / 2.0).max(1.0);
                let left_rect = CGRect::new(
                    CGPoint::new(bounds.origin.x, bounds.origin.y),
                    CGSize::new(half_w, bounds.size.height),
                );
                let right_rect = CGRect::new(
                    CGPoint::new(bounds.origin.x + half_w + gap, bounds.origin.y),
                    CGSize::new(half_w, bounds.size.height),
                );
                if let Some(side) = &state.left {
                    draw_side_pane(&cg, left_rect, side);
                }
                if let Some(side) = &state.right {
                    draw_side_pane(&cg, right_rect, side);
                }
                // Subtle center divider.
                NSColor::colorWithWhite_alpha(1.0, 0.16).setFill();
                objc2_app_kit::NSRectFillUsingOperation(
                    CGRect::new(
                        CGPoint::new(bounds.origin.x + half_w, bounds.origin.y + 8.0),
                        CGSize::new(gap, (bounds.size.height - 16.0).max(0.0)),
                    ),
                    objc2_app_kit::NSCompositingOperation::SourceOver,
                );
            }
            PreviewMode::Diff => {
                let inset = CGRect::new(
                    CGPoint::new(bounds.origin.x + 12.0, bounds.origin.y + 34.0),
                    CGSize::new(
                        (bounds.size.width - 24.0).max(1.0),
                        (bounds.size.height - 68.0).max(1.0),
                    ),
                );
                if let Some(img) = &state.diff {
                    draw_aspect_fit(&cg, inset, img);
                }
                let pill_y = bounds.origin.y + bounds.size.height - 10.0;
                draw_pill(
                    "Difference (×4 amplified)",
                    CGPoint::new(bounds.origin.x + 10.0, pill_y),
                    &NSColor::colorWithRed_green_blue_alpha(0.22, 0.36, 0.62, 0.90),
                );
                if !state.diff_note.is_empty() {
                    draw_bottom_caption(bounds, &state.diff_note);
                }
            }
        }
    }
}

fn draw_side_pane(cg: &CGContext, rect: CGRect, side: &CompareSide) {
    let img_rect = CGRect::new(
        CGPoint::new(rect.origin.x + 10.0, rect.origin.y + 32.0),
        CGSize::new(
            (rect.size.width - 20.0).max(1.0),
            (rect.size.height - 64.0).max(1.0),
        ),
    );
    if let Some(img) = &side.image {
        draw_aspect_fit(cg, img_rect, img);
    }
    let pill_color = if side.badge_is_keep {
        NSColor::colorWithRed_green_blue_alpha(0.14, 0.56, 0.30, 0.92)
    } else {
        NSColor::colorWithRed_green_blue_alpha(0.76, 0.22, 0.20, 0.92)
    };
    draw_pill(
        &side.badge,
        CGPoint::new(
            rect.origin.x + 10.0,
            rect.origin.y + rect.size.height - 10.0,
        ),
        &pill_color,
    );
    draw_bottom_caption(rect, &side.caption);
}

fn draw_aspect_fit(cg: &CGContext, rect: CGRect, image: &CGImage) {
    let iw = CGImage::width(Some(image)) as f64;
    let ih = CGImage::height(Some(image)) as f64;
    if iw <= 0.0 || ih <= 0.0 || rect.size.width <= 0.0 || rect.size.height <= 0.0 {
        return;
    }
    let scale = (rect.size.width / iw).min(rect.size.height / ih);
    let dw = iw * scale;
    let dh = ih * scale;
    let dst = CGRect::new(
        CGPoint::new(
            rect.origin.x + (rect.size.width - dw) / 2.0,
            rect.origin.y + (rect.size.height - dh) / 2.0,
        ),
        CGSize::new(dw, dh),
    );
    CGContext::save_g_state(Some(cg));
    CGContext::set_interpolation_quality(Some(cg), CGInterpolationQuality::High);
    CGContext::draw_image(Some(cg), dst, Some(image));
    CGContext::restore_g_state(Some(cg));
}

fn draw_pill(text: &str, top_left: CGPoint, bg: &NSColor) {
    let font = NSFont::systemFontOfSize_weight(10.5, 0.35);
    let fg = NSColor::whiteColor();
    let attrs = unsafe {
        NSDictionary::from_slices(
            &[NSFontAttributeName, NSForegroundColorAttributeName],
            &[font.as_ref() as &AnyObject, fg.as_ref()],
        )
    };
    let ns_text = NSString::from_str(text);
    let sz = unsafe { ns_text.sizeWithAttributes(Some(&attrs)) };
    let pad_x = 8.0;
    let pad_y = 3.0;
    let w = sz.width + pad_x * 2.0;
    let h = sz.height + pad_y * 2.0;
    let box_rect = CGRect::new(CGPoint::new(top_left.x, top_left.y - h), CGSize::new(w, h));
    bg.setFill();
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(box_rect, h / 2.0, h / 2.0).fill();
    unsafe {
        ns_text.drawAtPoint_withAttributes(
            CGPoint::new(box_rect.origin.x + pad_x, box_rect.origin.y + pad_y),
            Some(&attrs),
        );
    }
}

fn draw_bottom_caption(rect: CGRect, caption: &str) {
    let bar = CGRect::new(
        CGPoint::new(rect.origin.x + 6.0, rect.origin.y + 6.0),
        CGSize::new((rect.size.width - 12.0).max(1.0), 22.0),
    );
    NSColor::colorWithWhite_alpha(0.0, 0.45).setFill();
    NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(bar, 4.0, 4.0).fill();

    let style = NSMutableParagraphStyle::new();
    style.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
    style.setAlignment(NSTextAlignment::Center);
    let font = NSFont::systemFontOfSize(11.0);
    let fg = NSColor::colorWithWhite_alpha(0.94, 1.0);
    let attrs = unsafe {
        NSDictionary::from_slices(
            &[
                NSFontAttributeName,
                NSForegroundColorAttributeName,
                NSParagraphStyleAttributeName,
            ],
            &[font.as_ref() as &AnyObject, fg.as_ref(), style.as_ref()],
        )
    };
    let text_rect = CGRect::new(
        CGPoint::new(bar.origin.x + 6.0, bar.origin.y + 3.0),
        CGSize::new((bar.size.width - 12.0).max(1.0), 16.0),
    );
    let ns_text = NSString::from_str(caption);
    unsafe { ns_text.drawInRect_withAttributes(text_rect, Some(&attrs)) };
}

// ---------------------------------------------------------------------------
// Interactive Duplicate Review Window
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum GroupFilter {
    #[default]
    All,
    Exact,
    NearIdentical,
}

const LEFT_PANE_W: f64 = 292.0;
const TOP_BAR_H: f64 = 46.0;
const BOTTOM_BAR_H: f64 = 50.0;
const PREVIEW_HEADER_H: f64 = 34.0;
const FILE_ACTIONS_H: f64 = 34.0;
const GROUP_ROW_H: f64 = 52.0;
const FILE_ROW_H: f64 = 24.0;

pub struct ReviewIvars {
    delegate: OnceCell<Retained<AppDelegate>>,
    window: OnceCell<Retained<NSWindow>>,
    root: Option<PathBuf>,
    groups: RefCell<Vec<DuplicateGroup>>,
    filtered: RefCell<Vec<usize>>,
    filter: Cell<GroupFilter>,
    selected_group: Cell<Option<usize>>,
    selected_file_row: Cell<usize>,
    preview_mode: Cell<PreviewMode>,
    thumbs: RefCell<HashMap<PathBuf, Option<Retained<NSImage>>>>,
    previews: RefCell<HashMap<PathBuf, Option<CFRetained<CGImage>>>>,
    summary_label: OnceCell<Retained<NSTextField>>,
    filter_seg: OnceCell<Retained<NSSegmentedControl>>,
    top_sep: OnceCell<Retained<NSBox>>,
    bottom_sep: OnceCell<Retained<NSBox>>,
    v_sep: OnceCell<Retained<NSBox>>,
    groups_scroll: OnceCell<Retained<NSScrollView>>,
    groups_table: OnceCell<Retained<NSTableView>>,
    reason_label: OnceCell<Retained<NSTextField>>,
    preview_seg: OnceCell<Retained<NSSegmentedControl>>,
    canvas: OnceCell<Retained<DedupCompareCanvas>>,
    files_scroll: OnceCell<Retained<NSScrollView>>,
    files_table: OnceCell<Retained<NSTableView>>,
    keep_only_btn: OnceCell<Retained<NSButton>>,
    keep_all_group_btn: OnceCell<Retained<NSButton>>,
    reveal_btn: OnceCell<Retained<NSButton>>,
    keep_all_btn: OnceCell<Retained<NSButton>>,
    reset_btn: OnceCell<Retained<NSButton>>,
    cancel_btn: OnceCell<Retained<NSButton>>,
    trash_btn: OnceCell<Retained<NSButton>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlickliDedupReviewController"]
    #[ivars = ReviewIvars]
    pub struct DedupReviewController;

    unsafe impl NSObjectProtocol for DedupReviewController {}

    unsafe impl NSControlTextEditingDelegate for DedupReviewController {}

    unsafe impl NSWindowDelegate for DedupReviewController {
        #[unsafe(method(windowDidResize:))]
        fn window_did_resize(&self, _notification: &NSNotification) {
            self.layout();
        }

        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            let _keep_alive = objc2::Message::retain(self);
            if let Some(window) = self.ivars().window.get() {
                window.setDelegate(None);
            }
            if let Some(table) = self.ivars().groups_table.get() {
                unsafe {
                    table.setDataSource(None);
                    table.setDelegate(None);
                }
            }
            if let Some(table) = self.ivars().files_table.get() {
                unsafe {
                    table.setDataSource(None);
                    table.setDelegate(None);
                }
            }
            if let Some(delegate) = self.ivars().delegate.get() {
                delegate.dedup_review_closed();
            }
        }
    }

    unsafe impl NSTableViewDataSource for DedupReviewController {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, table: &NSTableView) -> isize {
            if self.is_groups_table(table) {
                self.ivars().filtered.borrow().len() as isize
            } else {
                self.active_group_len() as isize
            }
        }
    }

    unsafe impl NSTableViewDelegate for DedupReviewController {
        #[unsafe(method_id(tableView:viewForTableColumn:row:))]
        #[unsafe(method_family = none)]
        fn view_for_table_column(
            &self,
            table: &NSTableView,
            column: Option<&NSTableColumn>,
            row: isize,
        ) -> Option<Retained<NSView>> {
            self.table_cell_view(table, column, row)
        }

        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_did_change(&self, notification: &NSNotification) {
            let Some(obj) = notification.object() else {
                return;
            };
            let Ok(table) = obj.downcast::<NSTableView>() else {
                return;
            };
            if self.is_groups_table(&table) {
                self.group_selection_changed();
            } else {
                self.file_selection_changed();
            }
        }
    }

    impl DedupReviewController {
        #[unsafe(method(filterChanged:))]
        fn filter_changed(&self, _sender: Option<&AnyObject>) {
            let seg = self
                .ivars()
                .filter_seg
                .get()
                .map_or(0, |s| s.selectedSegment());
            let next = match seg {
                1 => GroupFilter::Exact,
                2 => GroupFilter::NearIdentical,
                _ => GroupFilter::All,
            };
            self.ivars().filter.set(next);
            self.rebuild_filtered();
        }

        #[unsafe(method(previewModeChanged:))]
        fn preview_mode_changed(&self, _sender: Option<&AnyObject>) {
            let seg = self
                .ivars()
                .preview_seg
                .get()
                .map_or(0, |s| s.selectedSegment());
            self.ivars().preview_mode.set(if seg == 1 {
                PreviewMode::Diff
            } else {
                PreviewMode::SideBySide
            });
            self.refresh_preview();
        }

        #[unsafe(method(toggleFileTrash:))]
        fn toggle_file_trash(&self, sender: Option<&AnyObject>) {
            let Some(btn) = sender.and_then(|s| s.downcast_ref::<NSButton>()) else {
                return;
            };
            let Ok(row) = usize::try_from(btn.tag()) else {
                return;
            };
            let want_trash = btn.state() != 0;
            let Some(g_idx) = self.ivars().selected_group.get() else {
                return;
            };
            {
                let mut groups = self.ivars().groups.borrow_mut();
                let Some(group) = groups.get_mut(g_idx) else {
                    return;
                };
                if row >= group.items.len() {
                    return;
                }
                if want_trash {
                    // Never allow marking every copy in a group for Trash.
                    let kept_others = group
                        .items
                        .iter()
                        .enumerate()
                        .filter(|&(i, it)| i != row && it.keep)
                        .count();
                    if kept_others == 0 {
                        if group.items.len() == 2 {
                            // In a 2-file group, checking Trash on the keeper swaps Keep to the other copy.
                            let other = 1 - row;
                            group.items[row].keep = false;
                            group.items[other].keep = true;
                        } else {
                            btn.setState(0);
                            objc2_app_kit::NSBeep();
                            return;
                        }
                    } else {
                        group.items[row].keep = false;
                    }
                } else {
                    group.items[row].keep = true;
                }
            }
            self.refresh_after_mutation();
        }

        #[unsafe(method(keepOnlySelected:))]
        fn keep_only_selected(&self, _sender: Option<&AnyObject>) {
            let Some(g_idx) = self.ivars().selected_group.get() else {
                return;
            };
            let row = self.ivars().selected_file_row.get();
            {
                let mut groups = self.ivars().groups.borrow_mut();
                let Some(group) = groups.get_mut(g_idx) else {
                    return;
                };
                if row >= group.items.len() {
                    return;
                }
                for (i, item) in group.items.iter_mut().enumerate() {
                    item.keep = i == row;
                }
            }
            self.refresh_after_mutation();
        }

        #[unsafe(method(keepAllInGroup:))]
        fn keep_all_in_group(&self, _sender: Option<&AnyObject>) {
            let Some(g_idx) = self.ivars().selected_group.get() else {
                return;
            };
            {
                let mut groups = self.ivars().groups.borrow_mut();
                let Some(group) = groups.get_mut(g_idx) else {
                    return;
                };
                for item in &mut group.items {
                    item.keep = true;
                }
            }
            self.refresh_after_mutation();
        }

        #[unsafe(method(revealSelectedFile:))]
        fn reveal_selected_file(&self, _sender: Option<&AnyObject>) {
            let Some(g_idx) = self.ivars().selected_group.get() else {
                return;
            };
            let row = self.ivars().selected_file_row.get();
            let path = {
                let groups = self.ivars().groups.borrow();
                groups
                    .get(g_idx)
                    .and_then(|g| g.items.get(row))
                    .map(|item| item.meta.path.clone())
            };
            if let Some(url) = path.and_then(NSURL::from_file_path) {
                NSWorkspace::sharedWorkspace()
                    .activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
            }
        }

        #[unsafe(method(keepAllGroups:))]
        fn keep_all_groups(&self, _sender: Option<&AnyObject>) {
            for group in self.ivars().groups.borrow_mut().iter_mut() {
                for item in &mut group.items {
                    item.keep = true;
                }
            }
            self.refresh_after_mutation();
        }

        #[unsafe(method(selectRecommended:))]
        fn select_recommended(&self, _sender: Option<&AnyObject>) {
            for group in self.ivars().groups.borrow_mut().iter_mut() {
                for (i, item) in group.items.iter_mut().enumerate() {
                    item.keep = i == 0;
                }
            }
            self.refresh_after_mutation();
        }

        #[unsafe(method(cancelReview:))]
        fn cancel_review(&self, _sender: Option<&AnyObject>) {
            let _keep_alive = objc2::Message::retain(self);
            if let Some(window) = self.ivars().window.get() {
                window.close();
            }
        }

        #[unsafe(method(confirmTrash:))]
        fn confirm_trash(&self, _sender: Option<&AnyObject>) {
            let _keep_alive = objc2::Message::retain(self);
            let to_trash: Vec<PathBuf> = self
                .ivars()
                .groups
                .borrow()
                .iter()
                .flat_map(|group| {
                    // Belt-and-suspenders guard: never trash every file in a group.
                    let keep_count = group.items.iter().filter(|it| it.keep).count();
                    group
                        .items
                        .iter()
                        .enumerate()
                        .filter(move |&(i, it)| !it.keep && (keep_count > 0 || i > 0))
                        .map(|(_, it)| it.meta.path.clone())
                })
                .collect();
            if to_trash.is_empty() {
                return;
            }
            let delegate = self.ivars().delegate.get().cloned();
            if let Some(window) = self.ivars().window.get() {
                window.close();
            }
            if let Some(delegate) = delegate {
                delegate.commit_dedup_trash(&to_trash);
            }
        }
    }
);

impl DedupReviewController {
    pub fn show(
        mtm: MainThreadMarker,
        delegate: &Retained<AppDelegate>,
        result: DedupResult,
    ) -> Retained<Self> {
        let controller = Self::alloc(mtm).set_ivars(ReviewIvars {
            delegate: OnceCell::new(),
            window: OnceCell::new(),
            root: result.root.clone(),
            groups: RefCell::new(result.groups),
            filtered: RefCell::new(Vec::new()),
            filter: Cell::new(GroupFilter::All),
            selected_group: Cell::new(None),
            selected_file_row: Cell::new(1),
            preview_mode: Cell::new(PreviewMode::SideBySide),
            thumbs: RefCell::new(HashMap::new()),
            previews: RefCell::new(HashMap::new()),
            summary_label: OnceCell::new(),
            filter_seg: OnceCell::new(),
            top_sep: OnceCell::new(),
            bottom_sep: OnceCell::new(),
            v_sep: OnceCell::new(),
            groups_scroll: OnceCell::new(),
            groups_table: OnceCell::new(),
            reason_label: OnceCell::new(),
            preview_seg: OnceCell::new(),
            canvas: OnceCell::new(),
            files_scroll: OnceCell::new(),
            files_table: OnceCell::new(),
            keep_only_btn: OnceCell::new(),
            keep_all_group_btn: OnceCell::new(),
            reveal_btn: OnceCell::new(),
            keep_all_btn: OnceCell::new(),
            reset_btn: OnceCell::new(),
            cancel_btn: OnceCell::new(),
            trash_btn: OnceCell::new(),
        });
        let controller: Retained<Self> = unsafe { msg_send![super(controller), init] };
        let _ = controller.ivars().delegate.set(delegate.clone());
        controller.build_window(mtm);
        controller.rebuild_filtered();
        if let Some(window) = controller.ivars().window.get() {
            window.center();
            window.makeKeyAndOrderFront(None);
            if let Some(groups_table) = controller.ivars().groups_table.get() {
                window.makeFirstResponder(Some(groups_table));
            }
        }
        controller
    }

    pub fn close(&self) {
        if let Some(window) = self.ivars().window.get() {
            window.close();
        }
    }

    fn build_window(&self, mtm: MainThreadMarker) {
        let frame = NSRect::new(CGPoint::new(160.0, 140.0), CGSize::new(980.0, 640.0));
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                NSWindow::alloc(mtm),
                frame,
                NSWindowStyleMask::Titled
                    | NSWindowStyleMask::Closable
                    | NSWindowStyleMask::Miniaturizable
                    | NSWindowStyleMask::Resizable,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        window.setCollectionBehavior(NSWindowCollectionBehavior::FullScreenNone);
        window.setRestorable(false);
        unsafe { window.setReleasedWhenClosed(false) };
        window.setMinSize(CGSize::new(760.0, 500.0));
        let title = match &self.ivars().root {
            Some(root) => format!("Duplicates — {}", folder_label(root)),
            None => "Duplicates".to_owned(),
        };
        window.setTitle(&NSString::from_str(&title));
        window.setDelegate(Some(ProtocolObject::from_ref(self)));

        let content = NSView::initWithFrame(
            NSView::alloc(mtm),
            NSRect::new(CGPoint::new(0.0, 0.0), frame.size),
        );

        let summary = NSTextField::labelWithString(ns_string!(""), mtm);
        summary.setFont(Some(&NSFont::systemFontOfSize_weight(13.0, 0.25)));
        summary.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        content.addSubview(&summary);

        let filter_seg = NSSegmentedControl::new(mtm);
        filter_seg.setSegmentCount(3);
        filter_seg.setSegmentStyle(NSSegmentStyle::Automatic);
        filter_seg.setTrackingMode(NSSegmentSwitchTracking::SelectOne);
        filter_seg.setSelectedSegment(0);
        unsafe {
            filter_seg.setTarget(Some(self));
            filter_seg.setAction(Some(sel!(filterChanged:)));
        }
        content.addSubview(&filter_seg);

        let make_sep = || {
            let line = NSBox::new(mtm);
            line.setBoxType(NSBoxType::Separator);
            content.addSubview(&line);
            line
        };
        let top_sep = make_sep();
        let bottom_sep = make_sep();
        let v_sep = make_sep();

        // Left: duplicate groups list.
        let groups_table = NSTableView::new(mtm);
        let group_col =
            NSTableColumn::initWithIdentifier(NSTableColumn::alloc(mtm), ns_string!("group"));
        group_col.setWidth(LEFT_PANE_W - 18.0);
        group_col.setResizingMask(NSTableColumnResizingOptions::AutoresizingMask);
        groups_table.addTableColumn(&group_col);
        groups_table.setHeaderView(None);
        groups_table.setRowHeight(GROUP_ROW_H);
        groups_table.setAllowsMultipleSelection(false);
        groups_table.setAllowsEmptySelection(false);
        groups_table.setColumnAutoresizingStyle(
            NSTableViewColumnAutoresizingStyle::LastColumnOnlyAutoresizingStyle,
        );
        groups_table.setStyle(NSTableViewStyle::Inset);
        groups_table.setSelectionHighlightStyle(NSTableViewSelectionHighlightStyle::Regular);
        unsafe {
            groups_table.setDataSource(Some(ProtocolObject::from_ref(self)));
            groups_table.setDelegate(Some(ProtocolObject::from_ref(self)));
        }
        let groups_scroll = NSScrollView::new(mtm);
        groups_scroll.setHasVerticalScroller(true);
        groups_scroll.setAutohidesScrollers(true);
        groups_scroll.setDocumentView(Some(&groups_table));
        content.addSubview(&groups_scroll);

        // Right top header: reason + Side-by-Side / Diff toggle.
        let reason_label = NSTextField::labelWithString(ns_string!(""), mtm);
        reason_label.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.23)));
        reason_label.setTextColor(Some(&NSColor::secondaryLabelColor()));
        reason_label.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        content.addSubview(&reason_label);

        let preview_seg = NSSegmentedControl::new(mtm);
        preview_seg.setSegmentCount(2);
        preview_seg.setLabel_forSegment(ns_string!("Side-by-Side"), 0);
        preview_seg.setLabel_forSegment(ns_string!("Diff (×4)"), 1);
        preview_seg.setSegmentStyle(NSSegmentStyle::Automatic);
        preview_seg.setTrackingMode(NSSegmentSwitchTracking::SelectOne);
        preview_seg.setSelectedSegment(0);
        unsafe {
            preview_seg.setTarget(Some(self));
            preview_seg.setAction(Some(sel!(previewModeChanged:)));
        }
        content.addSubview(&preview_seg);

        // Right middle: custom visual comparison canvas.
        let canvas = DedupCompareCanvas::new(
            mtm,
            NSRect::new(CGPoint::new(0.0, 0.0), CGSize::new(400.0, 260.0)),
        );
        content.addSubview(&canvas);

        // Right bottom: per-group files table.
        let files_table = NSTableView::new(mtm);
        for (id, title, width, min_w, resizable) in [
            ("trash", "Trash", 56.0, 50.0, false),
            ("file", "File", 220.0, 120.0, true),
            ("dims", "Dimensions", 92.0, 82.0, false),
            ("format", "Format", 64.0, 56.0, false),
            ("size", "Size", 74.0, 64.0, false),
            ("note", "Match", 104.0, 88.0, false),
        ] {
            let col = NSTableColumn::initWithIdentifier(
                NSTableColumn::alloc(mtm),
                &NSString::from_str(id),
            );
            col.setTitle(&NSString::from_str(title));
            col.setWidth(width);
            col.setMinWidth(min_w);
            col.setResizingMask(if resizable {
                NSTableColumnResizingOptions::AutoresizingMask
                    | NSTableColumnResizingOptions::UserResizingMask
            } else {
                NSTableColumnResizingOptions::UserResizingMask
            });
            files_table.addTableColumn(&col);
        }
        files_table.setRowHeight(FILE_ROW_H);
        files_table.setUsesAlternatingRowBackgroundColors(true);
        files_table.setAllowsMultipleSelection(false);
        files_table.setColumnAutoresizingStyle(
            NSTableViewColumnAutoresizingStyle::UniformColumnAutoresizingStyle,
        );
        unsafe {
            files_table.setDataSource(Some(ProtocolObject::from_ref(self)));
            files_table.setDelegate(Some(ProtocolObject::from_ref(self)));
        }
        let files_scroll = NSScrollView::new(mtm);
        files_scroll.setHasVerticalScroller(true);
        files_scroll.setAutohidesScrollers(true);
        files_scroll.setBorderType(objc2_app_kit::NSBorderType::BezelBorder);
        files_scroll.setDocumentView(Some(&files_table));
        content.addSubview(&files_scroll);

        let make_btn = |title: &str, action: objc2::runtime::Sel| -> Retained<NSButton> {
            let btn = unsafe {
                NSButton::buttonWithTitle_target_action(
                    &NSString::from_str(title),
                    Some(self),
                    Some(action),
                    mtm,
                )
            };
            content.addSubview(&btn);
            btn
        };

        let keep_only_btn = make_btn("Keep Only Selected", sel!(keepOnlySelected:));
        let keep_all_group_btn = make_btn("Keep All in Group", sel!(keepAllInGroup:));
        let reveal_btn = make_btn("Reveal in Finder", sel!(revealSelectedFile:));

        let keep_all_btn = make_btn("Keep All", sel!(keepAllGroups:));
        let reset_btn = make_btn("Select Recommended", sel!(selectRecommended:));
        let cancel_btn = make_btn("Cancel", sel!(cancelReview:));
        cancel_btn.setKeyEquivalent(ns_string!("\u{1b}"));
        let trash_btn = make_btn("Move Duplicates to Trash", sel!(confirmTrash:));
        trash_btn.setKeyEquivalent(ns_string!("\r"));

        window.setContentView(Some(&content));

        let iv = self.ivars();
        let _ = iv.window.set(window);
        let _ = iv.summary_label.set(summary);
        let _ = iv.filter_seg.set(filter_seg);
        let _ = iv.top_sep.set(top_sep);
        let _ = iv.bottom_sep.set(bottom_sep);
        let _ = iv.v_sep.set(v_sep);
        let _ = iv.groups_scroll.set(groups_scroll);
        let _ = iv.groups_table.set(groups_table);
        let _ = iv.reason_label.set(reason_label);
        let _ = iv.preview_seg.set(preview_seg);
        let _ = iv.canvas.set(canvas);
        let _ = iv.files_scroll.set(files_scroll);
        let _ = iv.files_table.set(files_table);
        let _ = iv.keep_only_btn.set(keep_only_btn);
        let _ = iv.keep_all_group_btn.set(keep_all_group_btn);
        let _ = iv.reveal_btn.set(reveal_btn);
        let _ = iv.keep_all_btn.set(keep_all_btn);
        let _ = iv.reset_btn.set(reset_btn);
        let _ = iv.cancel_btn.set(cancel_btn);
        let _ = iv.trash_btn.set(trash_btn);

        self.layout();
    }

    fn layout(&self) {
        let Some(window) = self.ivars().window.get() else {
            return;
        };
        let Some(content) = window.contentView() else {
            return;
        };
        let sz = content.bounds().size;
        let w = sz.width.max(760.0);
        let h = sz.height.max(500.0);
        let rect = |x, y, rw, rh| NSRect::new(CGPoint::new(x, y), CGSize::new(rw, rh));
        let iv = self.ivars();

        // Top bar.
        let top_y = h - TOP_BAR_H;
        let filter_w = 276.0;
        if let Some(seg) = iv.filter_seg.get() {
            seg.setFrame(rect(w - filter_w - 14.0, top_y + 10.0, filter_w, 26.0));
        }
        if let Some(lbl) = iv.summary_label.get() {
            lbl.setFrame(rect(
                16.0,
                top_y + 13.0,
                (w - filter_w - 42.0).max(120.0),
                20.0,
            ));
        }
        if let Some(sep) = iv.top_sep.get() {
            sep.setFrame(rect(0.0, top_y, w, 1.0));
        }

        // Bottom bar.
        if let Some(sep) = iv.bottom_sep.get() {
            sep.setFrame(rect(0.0, BOTTOM_BAR_H, w, 1.0));
        }
        let btn_y = 11.0;
        if let Some(btn) = iv.keep_all_btn.get() {
            btn.sizeToFit();
            let bw = btn.frame().size.width.max(88.0);
            btn.setFrame(rect(14.0, btn_y, bw, 28.0));
            if let Some(reset) = iv.reset_btn.get() {
                reset.sizeToFit();
                let rw = reset.frame().size.width.max(146.0);
                reset.setFrame(rect(14.0 + bw + 8.0, btn_y, rw, 28.0));
            }
        }
        let mut right_edge = w - 14.0;
        if let Some(trash) = iv.trash_btn.get() {
            trash.sizeToFit();
            let tw = (trash.frame().size.width + 12.0).max(180.0);
            right_edge -= tw;
            trash.setFrame(rect(right_edge, btn_y, tw, 28.0));
            right_edge -= 10.0;
        }
        if let Some(cancel) = iv.cancel_btn.get() {
            let cw = 82.0;
            right_edge -= cw;
            cancel.setFrame(rect(right_edge, btn_y, cw, 28.0));
        }

        // Body split.
        let body_y = BOTTOM_BAR_H + 1.0;
        let body_h = (top_y - body_y).max(120.0);
        if let Some(scroll) = iv.groups_scroll.get() {
            scroll.setFrame(rect(0.0, body_y, LEFT_PANE_W, body_h));
        }
        if let Some(sep) = iv.v_sep.get() {
            sep.setFrame(rect(LEFT_PANE_W, body_y, 1.0, body_h));
        }

        // Right detail pane.
        let rx = LEFT_PANE_W + 13.0;
        let rw = (w - rx - 14.0).max(260.0);
        let header_y = top_y - PREVIEW_HEADER_H;
        let seg_w = 192.0;
        if let Some(seg) = iv.preview_seg.get() {
            seg.setFrame(rect(rx + rw - seg_w, header_y + 4.0, seg_w, 24.0));
        }
        if let Some(lbl) = iv.reason_label.get() {
            lbl.setFrame(rect(
                rx,
                header_y + 7.0,
                (rw - seg_w - 12.0).max(80.0),
                18.0,
            ));
        }

        let avail_h = (header_y - body_y - FILE_ACTIONS_H - 22.0).max(160.0);
        let canvas_h = (avail_h * 0.56).round().max(150.0);
        let table_h = (avail_h - canvas_h - 10.0).max(90.0);
        let canvas_y = header_y - canvas_h - 4.0;
        let table_y = canvas_y - 10.0 - table_h;
        let actions_y = body_y + 6.0;

        if let Some(canvas) = iv.canvas.get() {
            canvas.setFrame(rect(rx, canvas_y, rw, canvas_h));
        }
        if let Some(scroll) = iv.files_scroll.get() {
            scroll.setFrame(rect(rx, table_y, rw, table_h));
        }

        let mut ax = rx;
        for btn_cell in [&iv.keep_only_btn, &iv.keep_all_group_btn, &iv.reveal_btn] {
            if let Some(btn) = btn_cell.get() {
                btn.sizeToFit();
                let bw = btn.frame().size.width.max(110.0);
                btn.setFrame(rect(ax, actions_y, bw, 26.0));
                ax += bw + 8.0;
            }
        }
    }

    fn is_groups_table(&self, table: &NSTableView) -> bool {
        self.ivars()
            .groups_table
            .get()
            .is_some_and(|t| std::ptr::eq(std::ptr::from_ref(&**t), table))
    }

    fn table_cell_view(
        &self,
        table: &NSTableView,
        column: Option<&NSTableColumn>,
        row: isize,
    ) -> Option<Retained<NSView>> {
        let row = usize::try_from(row).ok()?;
        if self.is_groups_table(table) {
            self.group_row_view(row)
        } else {
            let col_id = column?.identifier().to_string();
            self.file_cell_view(&col_id, row)
        }
    }

    fn active_group_len(&self) -> usize {
        let Some(g_idx) = self.ivars().selected_group.get() else {
            return 0;
        };
        self.ivars()
            .groups
            .borrow()
            .get(g_idx)
            .map_or(0, |g| g.items.len())
    }

    fn update_filter_labels(&self) {
        let groups = self.ivars().groups.borrow();
        let all = groups.len();
        let exact = groups.iter().filter(|g| g.kind == MatchKind::Exact).count();
        let near = all - exact;
        if let Some(seg) = self.ivars().filter_seg.get() {
            seg.setLabel_forSegment(&NSString::from_str(&format!("All ({all})")), 0);
            seg.setLabel_forSegment(&NSString::from_str(&format!("Exact ({exact})")), 1);
            seg.setLabel_forSegment(&NSString::from_str(&format!("Near-identical ({near})")), 2);
            seg.setEnabled_forSegment(exact > 0, 1);
            seg.setEnabled_forSegment(near > 0, 2);
        }
    }

    fn update_summary_and_buttons(&self) {
        let groups = self.ivars().groups.borrow();
        let total_groups = groups.len();
        let mut trash_files = 0usize;
        let mut trash_bytes = 0u64;
        for g in groups.iter() {
            trash_files += g.trash_count();
            trash_bytes += g.recoverable_bytes();
        }
        let summary = if trash_files == 0 {
            format!(
                "{} duplicate {} · keeping all files",
                count_text(total_groups),
                if total_groups == 1 { "group" } else { "groups" }
            )
        } else {
            format!(
                "{} duplicate {} · {} {} marked for Trash ({} recoverable)",
                count_text(total_groups),
                if total_groups == 1 { "group" } else { "groups" },
                count_text(trash_files),
                if trash_files == 1 { "file" } else { "files" },
                format_bytes(trash_bytes)
            )
        };
        if let Some(lbl) = self.ivars().summary_label.get() {
            lbl.setStringValue(&NSString::from_str(&summary));
        }
        if let Some(btn) = self.ivars().trash_btn.get() {
            btn.setEnabled(trash_files > 0);
            let title = match trash_files {
                0 => "Move Duplicates to Trash".to_owned(),
                1 => format!("Move 1 Duplicate to Trash ({})", format_bytes(trash_bytes)),
                n => format!(
                    "Move {} Duplicates to Trash ({})",
                    count_text(n),
                    format_bytes(trash_bytes)
                ),
            };
            btn.setTitle(&NSString::from_str(&title));
        }
        let has_group = self.ivars().selected_group.get().is_some();
        for cell in [
            &self.ivars().keep_only_btn,
            &self.ivars().keep_all_group_btn,
            &self.ivars().reveal_btn,
        ] {
            if let Some(btn) = cell.get() {
                btn.setEnabled(has_group);
            }
        }
        self.layout();
    }

    fn rebuild_filtered(&self) {
        self.update_filter_labels();
        let filter = self.ivars().filter.get();
        let prev_selected = self.ivars().selected_group.get();
        let indices: Vec<usize> = self
            .ivars()
            .groups
            .borrow()
            .iter()
            .enumerate()
            .filter(|(_, g)| match filter {
                GroupFilter::All => true,
                GroupFilter::Exact => g.kind == MatchKind::Exact,
                GroupFilter::NearIdentical => g.kind != MatchKind::Exact,
            })
            .map(|(i, _)| i)
            .collect();
        let target = if indices.is_empty() {
            None
        } else {
            let row = prev_selected
                .and_then(|prev| indices.iter().position(|&idx| idx == prev))
                .unwrap_or(0);
            Some((row, indices[row]))
        };
        *self.ivars().filtered.borrow_mut() = indices;

        if let Some(table) = self.ivars().groups_table.get() {
            table.reloadData();
            if let Some((target_row, group_idx)) = target {
                let set = NSIndexSet::indexSetWithIndex(target_row);
                table.selectRowIndexes_byExtendingSelection(&set, false);
                table.scrollRowToVisible(target_row as isize);
                self.ivars().selected_group.set(Some(group_idx));
                self.reset_file_selection_for_group();
                self.reload_active_group();
            } else {
                self.ivars().selected_group.set(None);
                self.reload_active_group();
            }
        }
        self.update_summary_and_buttons();
    }

    fn group_selection_changed(&self) {
        let Some(table) = self.ivars().groups_table.get() else {
            return;
        };
        let row = table.selectedRow();
        let next = usize::try_from(row)
            .ok()
            .and_then(|r| self.ivars().filtered.borrow().get(r).copied());
        if self.ivars().selected_group.get() != next {
            self.ivars().selected_group.set(next);
            self.reset_file_selection_for_group();
            self.reload_active_group();
        }
    }

    fn reset_file_selection_for_group(&self) {
        let Some(g_idx) = self.ivars().selected_group.get() else {
            self.ivars().selected_file_row.set(0);
            return;
        };
        let default_row = {
            let groups = self.ivars().groups.borrow();
            groups.get(g_idx).map_or(0, |g| {
                let keeper = g.keeper_index();
                g.items
                    .iter()
                    .enumerate()
                    .find(|&(i, it)| i != keeper && !it.keep)
                    .or_else(|| g.items.iter().enumerate().find(|&(i, _)| i != keeper))
                    .map_or(0, |(i, _)| i)
            })
        };
        self.ivars().selected_file_row.set(default_row);
    }

    fn file_selection_changed(&self) {
        let Some(table) = self.ivars().files_table.get() else {
            return;
        };
        let row = table.selectedRow();
        if let Ok(r) = usize::try_from(row) {
            if r < self.active_group_len() {
                self.ivars().selected_file_row.set(r);
                self.refresh_preview();
            }
        }
    }

    fn reload_active_group(&self) {
        if let Some(table) = self.ivars().files_table.get() {
            table.reloadData();
            let len = self.active_group_len();
            if len > 0 {
                let row = self.ivars().selected_file_row.get().min(len - 1);
                self.ivars().selected_file_row.set(row);
                let set = NSIndexSet::indexSetWithIndex(row);
                table.selectRowIndexes_byExtendingSelection(&set, false);
            }
        }
        self.refresh_preview();
    }

    fn refresh_after_mutation(&self) {
        if let Some(groups_table) = self.ivars().groups_table.get() {
            let selected = groups_table.selectedRow();
            groups_table.reloadData();
            if selected >= 0 {
                let set = NSIndexSet::indexSetWithIndex(selected as usize);
                groups_table.selectRowIndexes_byExtendingSelection(&set, false);
            }
        }
        self.reload_active_group();
        self.update_summary_and_buttons();
    }

    fn refresh_preview(&self) {
        let Some(canvas) = self.ivars().canvas.get() else {
            return;
        };
        let Some(g_idx) = self.ivars().selected_group.get() else {
            if let Some(lbl) = self.ivars().reason_label.get() {
                lbl.setStringValue(ns_string!(""));
            }
            canvas.set_content(PreviewMode::SideBySide, None, None, None, String::new());
            return;
        };
        let (reason, keeper_item, right_item) = {
            let groups = self.ivars().groups.borrow();
            let Some(group) = groups.get(g_idx) else {
                return;
            };
            let keeper_idx = group.keeper_index();
            let sel_idx = self
                .ivars()
                .selected_file_row
                .get()
                .min(group.items.len().saturating_sub(1));
            let compare_idx = if sel_idx == keeper_idx {
                group
                    .items
                    .iter()
                    .enumerate()
                    .find(|&(i, _)| i != keeper_idx)
                    .map_or(keeper_idx, |(i, _)| i)
            } else {
                sel_idx
            };
            (
                group.reason.clone(),
                group.items[keeper_idx].clone(),
                group.items[compare_idx].clone(),
            )
        };

        if let Some(lbl) = self.ivars().reason_label.get() {
            lbl.setStringValue(&NSString::from_str(&reason));
        }

        let left_img = self.preview_image(&keeper_item.meta.path);
        let right_img = self.preview_image(&right_item.meta.path);
        let mode = self.ivars().preview_mode.get();

        let (diff_img, diff_note) = if mode == PreviewMode::Diff {
            let diff = match (&left_img, &right_img) {
                (Some(a), Some(b)) => dedup::render_diff_preview(a, b, 640),
                _ => None,
            };
            let note = match right_item.match_kind {
                MatchKind::Exact => "Byte-identical files — zero pixel difference".to_owned(),
                MatchKind::SamePixels => "Identical decoded pixels — zero pixel difference".to_owned(),
                MatchKind::NearIdentical => format!(
                    "{:.1}% visual match — dark areas are identical; faint outlines reflect compression/resizing",
                    right_item.similarity * 100.0
                ),
            };
            (diff, note)
        } else {
            (None, String::new())
        };

        let left_side = CompareSide {
            image: left_img,
            badge: if keeper_item.keep { "KEEP" } else { "TRASH" }.to_owned(),
            badge_is_keep: keeper_item.keep,
            caption: format_side_caption(&keeper_item),
        };
        let right_side = CompareSide {
            image: right_img,
            badge: if right_item.keep { "KEEP" } else { "TRASH" }.to_owned(),
            badge_is_keep: right_item.keep,
            caption: format_side_caption(&right_item),
        };
        canvas.set_content(mode, Some(left_side), Some(right_side), diff_img, diff_note);
    }

    fn thumb_image(&self, path: &Path) -> Option<Retained<NSImage>> {
        if let Some(cached) = self.ivars().thumbs.borrow().get(path) {
            return cached.clone();
        }
        let img = dedup::decode_preview_image(path, 96).map(|cg| ns_image(&cg));
        self.ivars()
            .thumbs
            .borrow_mut()
            .insert(path.to_path_buf(), img.clone());
        img
    }

    fn preview_image(&self, path: &Path) -> Option<CFRetained<CGImage>> {
        if let Some(cached) = self.ivars().previews.borrow().get(path) {
            return cached.clone();
        }
        // Keep cache bounded so reviewing thousands of groups stays light on RAM.
        {
            let mut cache = self.ivars().previews.borrow_mut();
            if cache.len() > 64 {
                cache.clear();
            }
        }
        let img = dedup::decode_preview_image(path, 768);
        self.ivars()
            .previews
            .borrow_mut()
            .insert(path.to_path_buf(), img.clone());
        img
    }

    fn group_row_view(&self, row: usize) -> Option<Retained<NSView>> {
        let g_idx = *self.ivars().filtered.borrow().get(row)?;
        let (title, subtitle, keeper_path, muted) = {
            let groups = self.ivars().groups.borrow();
            let group = groups.get(g_idx)?;
            let keeper = &group.items[group.keeper_index()];
            let trash_n = group.trash_count();
            let subtitle = if trash_n == 0 {
                format!(
                    "{} · {} files · Keeping all",
                    group.kind.label(),
                    group.items.len()
                )
            } else {
                format!(
                    "{} · {} files · Trash {} ({})",
                    group.kind.label(),
                    group.items.len(),
                    trash_n,
                    format_bytes(group.recoverable_bytes())
                )
            };
            (
                file_name(&keeper.meta.path),
                subtitle,
                keeper.meta.path.clone(),
                trash_n == 0,
            )
        };

        let mtm = self.mtm();
        let cell = NSTableCellView::initWithFrame(
            NSTableCellView::alloc(mtm),
            NSRect::new(
                CGPoint::new(0.0, 0.0),
                CGSize::new(LEFT_PANE_W - 20.0, GROUP_ROW_H),
            ),
        );

        let thumb = NSImageView::initWithFrame(
            NSImageView::alloc(mtm),
            NSRect::new(CGPoint::new(6.0, 5.0), CGSize::new(42.0, 42.0)),
        );
        thumb.setImageScaling(NSImageScaling::ScaleProportionallyUpOrDown);
        thumb.setImage(self.thumb_image(&keeper_path).as_deref());
        cell.addSubview(&thumb);

        let text_x = 56.0;
        let text_w = LEFT_PANE_W - text_x - 24.0;
        let primary = NSTextField::labelWithString(&NSString::from_str(&title), mtm);
        primary.setFont(Some(&NSFont::systemFontOfSize_weight(12.5, 0.23)));
        primary.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        primary.setFrame(NSRect::new(
            CGPoint::new(text_x, 26.0),
            CGSize::new(text_w, 18.0),
        ));
        primary.setAutoresizingMask(objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable);
        if muted {
            primary.setTextColor(Some(&NSColor::secondaryLabelColor()));
        }
        cell.addSubview(&primary);

        let secondary = NSTextField::labelWithString(&NSString::from_str(&subtitle), mtm);
        secondary.setFont(Some(&NSFont::systemFontOfSize(11.0)));
        secondary.setTextColor(Some(&NSColor::secondaryLabelColor()));
        secondary.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        secondary.setFrame(NSRect::new(
            CGPoint::new(text_x, 8.0),
            CGSize::new(text_w, 15.0),
        ));
        secondary.setAutoresizingMask(objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable);
        cell.addSubview(&secondary);

        Some(Retained::into_super(cell))
    }

    fn file_cell_view(&self, col_id: &str, row: usize) -> Option<Retained<NSView>> {
        let g_idx = self.ivars().selected_group.get()?;
        let item = {
            let groups = self.ivars().groups.borrow();
            groups.get(g_idx)?.items.get(row)?.clone()
        };
        let mtm = self.mtm();
        let cell = NSTableCellView::initWithFrame(
            NSTableCellView::alloc(mtm),
            NSRect::new(CGPoint::new(0.0, 0.0), CGSize::new(120.0, FILE_ROW_H)),
        );

        if col_id == "trash" {
            let check = unsafe {
                NSButton::checkboxWithTitle_target_action(
                    ns_string!(""),
                    Some(self),
                    Some(sel!(toggleFileTrash:)),
                    mtm,
                )
            };
            check.setState(isize::from(!item.keep));
            check.setTag(row as isize);
            check.setFrame(NSRect::new(
                CGPoint::new(18.0, 3.0),
                CGSize::new(22.0, 18.0),
            ));
            cell.addSubview(&check);
            return Some(Retained::into_super(cell));
        }

        let (text, align, secondary) = match col_id {
            "file" => {
                let display = relative_display(&item.meta.path, self.ivars().root.as_deref());
                (display, NSTextAlignment::Left, false)
            }
            "dims" => {
                let dims = if item.meta.width > 0 && item.meta.height > 0 {
                    format!("{} × {}", item.meta.width, item.meta.height)
                } else {
                    "—".to_owned()
                };
                (dims, NSTextAlignment::Right, true)
            }
            "format" => (item.meta.format_name.clone(), NSTextAlignment::Left, true),
            "size" => (format_bytes(item.meta.size), NSTextAlignment::Right, true),
            "note" => {
                let label = if item.keep {
                    format!("Keep · {}", item.note)
                } else {
                    item.note.clone()
                };
                (label, NSTextAlignment::Left, !item.keep)
            }
            _ => (String::new(), NSTextAlignment::Left, false),
        };

        let field = NSTextField::labelWithString(&NSString::from_str(&text), mtm);
        field.setFont(Some(&NSFont::systemFontOfSize_weight(
            12.0,
            if col_id == "file" && item.keep {
                0.25
            } else {
                0.0
            },
        )));
        field.setAlignment(align);
        field.setLineBreakMode(NSLineBreakMode::ByTruncatingMiddle);
        if secondary {
            field.setTextColor(Some(&NSColor::secondaryLabelColor()));
        } else if col_id == "note" && item.keep {
            field.setTextColor(Some(&NSColor::systemGreenColor()));
        }
        field.setFrame(NSRect::new(
            CGPoint::new(4.0, 3.0),
            CGSize::new(112.0, 18.0),
        ));
        field.setAutoresizingMask(objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable);
        if col_id == "file" {
            field.setToolTip(Some(&NSString::from_str(&item.meta.path.to_string_lossy())));
        }
        cell.addSubview(&field);
        Some(Retained::into_super(cell))
    }
}

fn format_side_caption(item: &dedup::DuplicateItem) -> String {
    let name = file_name(&item.meta.path);
    let dims = if item.meta.width > 0 && item.meta.height > 0 {
        format!("{}×{}", item.meta.width, item.meta.height)
    } else {
        String::new()
    };
    let size = format_bytes(item.meta.size);
    if dims.is_empty() {
        format!("{name} · {} · {size}", item.meta.format_name)
    } else {
        format!("{name} · {dims} · {} · {size}", item.meta.format_name)
    }
}

fn relative_display(path: &Path, root: Option<&Path>) -> String {
    if let Some(root) = root {
        if let Ok(rel) = path.strip_prefix(root) {
            return rel.to_string_lossy().into_owned();
        }
    }
    file_name(path)
}
