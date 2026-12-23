//! Modal options dialog for compressing selected images or an entire folder.

use std::cell::{Cell, OnceCell};
use std::path::PathBuf;

use blickli_core::messages::{folder_label, format_bytes};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::{define_class, msg_send, sel, DefinedClass, MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSButton, NSPopUpButton, NSTextField,
};
use objc2_core_foundation::CGSize;
use objc2_foundation::{ns_string, NSObject, NSObjectProtocol, NSString};

use crate::compress::{
    self, CompressOptions, FallbackFormat, MaxDimensions, FALLBACK_PRESETS, MAX_DIMS_PRESETS,
    TARGET_KB_PRESETS,
};
use crate::info::count_text;
use crate::options_dialog::{FileList, FolderFiles, FolderScope, Form};

pub enum CompressScope {
    Selection(Vec<PathBuf>),
    Folder(FolderScope),
}

enum ScopeInventory {
    Selection {
        supported: FileList,
        /// How many images were selected, in any format.
        selected: usize,
    },
    Folder(FolderFiles),
}

impl ScopeInventory {
    fn files(&self, recursive: bool) -> &[(PathBuf, u64)] {
        match self {
            ScopeInventory::Selection { supported, .. } => supported,
            ScopeInventory::Folder(files) => files.get(recursive),
        }
    }
}

pub struct DialogIvars {
    inventory: OnceCell<ScopeInventory>,
    recursive: Cell<bool>,
    options: Cell<CompressOptions>,
    summary_label: OnceCell<Retained<NSTextField>>,
    compress_button: OnceCell<Retained<NSButton>>,
    target_popup: OnceCell<Retained<NSPopUpButton>>,
    dims_popup: OnceCell<Retained<NSPopUpButton>>,
    fallback_popup: OnceCell<Retained<NSPopUpButton>>,
    subfolders_check: OnceCell<Retained<NSButton>>,
}

impl Default for DialogIvars {
    fn default() -> Self {
        Self {
            inventory: OnceCell::new(),
            recursive: Cell::new(true),
            options: Cell::new(CompressOptions::default()),
            summary_label: OnceCell::new(),
            compress_button: OnceCell::new(),
            target_popup: OnceCell::new(),
            dims_popup: OnceCell::new(),
            fallback_popup: OnceCell::new(),
            subfolders_check: OnceCell::new(),
        }
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "BlickliCompressDialog"]
    #[ivars = DialogIvars]
    struct CompressDialogController;

    unsafe impl NSObjectProtocol for CompressDialogController {}

    impl CompressDialogController {
        #[unsafe(method(targetChanged:))]
        fn target_changed(&self, _sender: Option<&AnyObject>) {
            let mut opts = self.ivars().options.get();
            if let Some(popup) = self.ivars().target_popup.get() {
                opts.target_kb = compress::normalize_target_kb(popup.selectedTag());
            }
            self.ivars().options.set(opts);
            self.refresh_summary();
        }

        #[unsafe(method(dimsChanged:))]
        fn dims_changed(&self, _sender: Option<&AnyObject>) {
            let mut opts = self.ivars().options.get();
            if let Some(popup) = self.ivars().dims_popup.get() {
                opts.max_dims = MaxDimensions::from_tag(popup.selectedTag());
            }
            self.ivars().options.set(opts);
        }

        #[unsafe(method(fallbackChanged:))]
        fn fallback_changed(&self, _sender: Option<&AnyObject>) {
            let mut opts = self.ivars().options.get();
            if let Some(popup) = self.ivars().fallback_popup.get() {
                opts.fallback = FallbackFormat::from_tag(popup.selectedTag());
            }
            self.ivars().options.set(opts);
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

impl CompressDialogController {
    fn new(mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(DialogIvars::default());
        unsafe { msg_send![super(this), init] }
    }

    fn oversized_paths(&self) -> Vec<PathBuf> {
        let Some(inv) = self.ivars().inventory.get() else {
            return Vec::new();
        };
        let limit = self.ivars().options.get().max_bytes();
        inv.files(self.ivars().recursive.get())
            .iter()
            .filter(|(_, size)| *size > limit)
            .map(|(path, _)| path.clone())
            .collect()
    }

    fn refresh_summary(&self) {
        let Some(inv) = self.ivars().inventory.get() else {
            return;
        };
        let limit = self.ivars().options.get().max_bytes();
        let limit_text = format_bytes(limit);
        let files = inv.files(self.ivars().recursive.get());
        let total = files.len();
        let over = files.iter().map(|&(_, size)| size).filter(|&size| size > limit);
        let (over_count, over_bytes) = (over.clone().count(), over.sum::<u64>());

        let single_selection = matches!(inv, ScopeInventory::Selection { selected: 1, .. });
        let text = if total == 0 {
            if matches!(inv, ScopeInventory::Folder(_)) {
                "No supported images found in this folder.".to_owned()
            } else {
                "No supported images in the current selection.".to_owned()
            }
        } else if total == 1 && single_selection {
            if over_count == 1 {
                format!(
                    "Image is {} (exceeds {limit_text} target).",
                    format_bytes(over_bytes)
                )
            } else {
                format!(
                    "Already {} (under {limit_text}) — choose a smaller target to compress.",
                    format_bytes(files[0].1)
                )
            }
        } else if over_count == 0 {
            format!(
                "All {} supported images are already under {limit_text}.",
                count_text(total)
            )
        } else if over_count == 1 {
            format!(
                "1 of {} supported images exceeds {limit_text} ({}).",
                count_text(total),
                format_bytes(over_bytes)
            )
        } else {
            format!(
                "{} of {} supported images exceed {limit_text} ({} total).",
                count_text(over_count),
                count_text(total),
                format_bytes(over_bytes)
            )
        };

        if let Some(label) = self.ivars().summary_label.get() {
            label.setStringValue(&NSString::from_str(&text));
        }
        if let Some(button) = self.ivars().compress_button.get() {
            button.setEnabled(over_count > 0);
            let title = match over_count {
                0 => "Compress".to_owned(),
                1 => "Compress 1 Image".to_owned(),
                n => format!("Compress {} Images", count_text(n)),
            };
            button.setTitle(&NSString::from_str(&title));
        }
    }
}

/// Show the modal Compress dialog and return `(chosen_options, oversized_paths)` if confirmed.
pub fn run_dialog(
    mtm: MainThreadMarker,
    scope: CompressScope,
    initial: CompressOptions,
) -> Option<(CompressOptions, Vec<PathBuf>)> {
    let title = match &scope {
        CompressScope::Folder(folder) => format!("Compress “{}”", folder_label(&folder.root)),
        CompressScope::Selection(paths) if paths.len() == 1 => {
            format!("Compress “{}”", crate::info::file_name(&paths[0]))
        }
        CompressScope::Selection(paths) => {
            format!("Compress {} selected images", count_text(paths.len()))
        }
    };
    let (inventory, folder_recursive) = match scope {
        CompressScope::Selection(paths) => {
            let inventory = ScopeInventory::Selection {
                supported: compress::inspect_paths(&paths),
                selected: paths.len(),
            };
            (inventory, None)
        }
        CompressScope::Folder(folder) => {
            let recursive = folder.initial_recursive;
            let files = FolderFiles::new(folder, compress::is_supported_path);
            (ScopeInventory::Folder(files), Some(recursive))
        }
    };

    let controller = CompressDialogController::new(mtm);
    let _ = controller.ivars().inventory.set(inventory);
    controller.ivars().recursive.set(folder_recursive.unwrap_or(false));
    controller.ivars().options.set(initial);

    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Informational);
    alert.setMessageText(&NSString::from_str(&title));
    alert.setInformativeText(ns_string!(
        "Keeps high quality by scaling oversized images before lowering quality. Originals are moved to Trash so Undo (⌘Z) restores them."
    ));
    let compress_btn = alert.addButtonWithTitle(ns_string!("Compress"));
    alert.addButtonWithTitle(ns_string!("Cancel"));
    let _ = controller.ivars().compress_button.set(compress_btn);

    let height = if folder_recursive.is_some() { 164.0 } else { 136.0 };
    let form = Form::new(mtm, CGSize::new(380.0, height), 220.0, &controller);
    let _ = controller.ivars().summary_label.set(form.summary(30.0));
    let _ = controller.ivars().target_popup.set(form.popup(
        "Target max size",
        sel!(targetChanged:),
        &TARGET_KB_PRESETS,
        initial.target_kb,
    ));
    let _ = controller.ivars().dims_popup.set(form.popup(
        "Max dimensions",
        sel!(dimsChanged:),
        &MAX_DIMS_PRESETS,
        initial.max_dims.tag(),
    ));
    let _ = controller.ivars().fallback_popup.set(form.popup(
        "Format fallback",
        sel!(fallbackChanged:),
        &FALLBACK_PRESETS,
        initial.fallback.tag(),
    ));
    if let Some(recursive) = folder_recursive {
        let check = form.subfolders_checkbox(sel!(subfoldersToggled:), recursive);
        let _ = controller.ivars().subfolders_check.set(check);
    }

    controller.refresh_summary();
    alert.setAccessoryView(Some(&form.view));

    if alert.runModal() != NSAlertFirstButtonReturn {
        return None;
    }
    let paths = controller.oversized_paths();
    (!paths.is_empty()).then(|| (controller.ivars().options.get(), paths))
}
