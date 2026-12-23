//! Parts shared by the Compress and Find Duplicates dialogs: folder listings and form rows.

use std::cell::{Cell, OnceCell};
use std::path::{Path, PathBuf};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSButton, NSColor, NSFont, NSPopUpButton, NSTextField, NSView};
use objc2_core_foundation::{CGPoint, CGSize};
use objc2_foundation::{ns_string, NSRect, NSString};

/// Image paths with their sizes in bytes.
pub type FileList = Vec<(PathBuf, u64)>;

/// The folder a dialog is opened for.
pub struct FolderScope {
    pub root: PathBuf,
    pub initial_recursive: bool,
    /// The images already listed for `initial_recursive`, to save walking the folder again.
    pub preloaded: Option<FileList>,
}

/// A folder's images with and without its subfolders, each listed when first needed.
pub struct FolderFiles {
    root: PathBuf,
    wanted: fn(&Path) -> bool,
    flat: OnceCell<FileList>,
    recursive: OnceCell<FileList>,
}

impl FolderFiles {
    /// Lists only the images `wanted` accepts.
    pub fn new(scope: FolderScope, wanted: fn(&Path) -> bool) -> Self {
        let files = FolderFiles {
            root: scope.root,
            wanted,
            flat: OnceCell::new(),
            recursive: OnceCell::new(),
        };
        if let Some(mut listed) = scope.preloaded {
            listed.retain(|(path, _)| wanted(path));
            let slot = if scope.initial_recursive {
                &files.recursive
            } else {
                &files.flat
            };
            let _ = slot.set(listed);
        }
        files
    }

    pub fn get(&self, recursive: bool) -> &[(PathBuf, u64)] {
        if recursive {
            return self.recursive.get_or_init(|| self.list(true));
        }
        self.flat.get_or_init(|| match self.recursive.get() {
            // The full listing holds the top level too.
            Some(all) => all
                .iter()
                .filter(|(path, _)| path.parent() == Some(&self.root))
                .cloned()
                .collect(),
            None => self.list(false),
        })
    }

    fn list(&self, recursive: bool) -> FileList {
        let mut files =
            blickli_core::collect_images(&self.root, recursive, crate::sidebar::is_package);
        files.retain(|(path, _)| (self.wanted)(path));
        files
    }
}

/// Rows of controls laid out from the top down, for an alert's accessory view.
pub struct Form<'a> {
    pub view: Retained<NSView>,
    mtm: MainThreadMarker,
    target: &'a AnyObject,
    width: f64,
    popup_width: f64,
    /// Top of the next row.
    top: Cell<f64>,
}

impl<'a> Form<'a> {
    /// Controls send their actions to `target`.
    pub fn new(
        mtm: MainThreadMarker,
        size: CGSize,
        popup_width: f64,
        target: &'a AnyObject,
    ) -> Self {
        let frame = NSRect::new(CGPoint::new(0.0, 0.0), size);
        Form {
            view: NSView::initWithFrame(NSView::alloc(mtm), frame),
            mtm,
            target,
            width: size.width,
            popup_width,
            top: Cell::new(size.height),
        }
    }

    /// Take the next `height` points and return where they start.
    fn row(&self, height: f64, gap: f64) -> f64 {
        let y = self.top.get() - height;
        self.top.set(y - gap);
        y
    }

    fn add(&self, view: &NSView, x: f64, y: f64, width: f64, height: f64) {
        view.setFrame(NSRect::new(CGPoint::new(x, y), CGSize::new(width, height)));
        self.view.addSubview(view);
    }

    /// A full-width line of text that wraps.
    pub fn summary(&self, height: f64) -> Retained<NSTextField> {
        let label = NSTextField::wrappingLabelWithString(ns_string!(""), self.mtm);
        label.setFont(Some(&NSFont::systemFontOfSize_weight(12.0, 0.23)));
        label.setTextColor(Some(&NSColor::labelColor()));
        self.add(&label, 0.0, self.row(height, 8.0), self.width, height);
        label
    }

    /// A captioned pop-up menu of `(title, tag)` entries.
    pub fn popup(
        &self,
        caption: &str,
        action: Sel,
        entries: &[(&str, isize)],
        selected_tag: isize,
    ) -> Retained<NSPopUpButton> {
        let y = self.row(26.0, 6.0);
        let popup_x = self.width - self.popup_width;
        let label = NSTextField::labelWithString(&NSString::from_str(caption), self.mtm);
        self.add(&label, 0.0, y + 4.0, popup_x - 8.0, 18.0);

        let popup = NSPopUpButton::new(self.mtm);
        for &(title, tag) in entries {
            popup.addItemWithTitle(&NSString::from_str(title));
            if let Some(item) = popup.lastItem() {
                item.setTag(tag);
            }
        }
        popup.selectItemWithTag(selected_tag);
        unsafe {
            popup.setTarget(Some(self.target));
            popup.setAction(Some(action));
        }
        self.add(&popup, popup_x, y, self.popup_width, 26.0);
        popup
    }

    pub fn subfolders_checkbox(&self, action: Sel, on: bool) -> Retained<NSButton> {
        let title = ns_string!("Include subfolders");
        let check = unsafe {
            NSButton::checkboxWithTitle_target_action(
                title,
                Some(self.target),
                Some(action),
                self.mtm,
            )
        };
        check.setState(isize::from(on));
        check.sizeToFit();
        let width = check.frame().size.width;
        let x = self.width - self.popup_width;
        self.add(&check, x, self.row(22.0, 2.0), width, 22.0);
        check
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::TempDir;

    fn is_png(path: &Path) -> bool {
        path.extension().is_some_and(|ext| ext == "png")
    }

    #[test]
    fn a_folder_lists_wanted_images_with_and_without_subfolders() {
        let dir = TempDir::new("folder-files");
        std::fs::create_dir(dir.join("sub")).unwrap();
        for name in ["a.png", "b.jpg", "sub/c.png"] {
            std::fs::write(dir.join(name), name).unwrap();
        }
        let scope = |initial_recursive, preloaded| FolderScope {
            root: dir.to_path_buf(),
            initial_recursive,
            preloaded,
        };
        let (top, below) = ((dir.join("a.png"), 5), (dir.join("sub/c.png"), 9));

        // In either order: listed from disk, or taken from the full listing.
        for recursive_first in [false, true] {
            let files = FolderFiles::new(scope(true, None), is_png);
            if recursive_first {
                files.get(true);
            }
            assert_eq!(files.get(false), std::slice::from_ref(&top));
            let mut all = files.get(true).to_vec();
            all.sort();
            assert_eq!(all, [top.clone(), below.clone()]);
        }

        // A known listing is used as it is, without the unwanted images.
        let known = vec![(dir.join("gone.png"), 1), (dir.join("b.jpg"), 5)];
        let files = FolderFiles::new(scope(true, Some(known)), is_png);
        assert_eq!(files.get(true), [(dir.join("gone.png"), 1)]);
        assert_eq!(files.get(false), [(dir.join("gone.png"), 1)]);
    }
}
