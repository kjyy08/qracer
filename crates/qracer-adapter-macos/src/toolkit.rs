use std::path::Path;

use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Toolkit {
    Flutter,
    Electron,
    Chromium,
    AppKit,
}

const FINGERPRINTS: [(&str, Toolkit); 3] = [
    ("FlutterMacOS.framework", Toolkit::Flutter),
    ("Electron Framework.framework", Toolkit::Electron),
    ("Chromium Embedded Framework.framework", Toolkit::Chromium),
];

const CHROMIUM_RESOURCE: &str = "chrome_100_percent.pak";

impl Toolkit {
    pub fn as_str(self) -> &'static str {
        match self {
            Toolkit::Flutter => "flutter",
            Toolkit::Electron => "electron",
            Toolkit::Chromium => "chromium",
            Toolkit::AppKit => "appkit",
        }
    }

    pub fn ladder(self) -> &'static [&'static str] {
        match self {
            Toolkit::Flutter | Toolkit::Chromium => &["AXEnhancedUserInterface"],
            Toolkit::Electron => &["AXManualAccessibility", "AXEnhancedUserInterface"],
            Toolkit::AppKit => &[],
        }
    }

    pub fn synthetic_activation(self) -> bool {
        matches!(self, Toolkit::Flutter | Toolkit::Electron)
    }

    pub fn needs_synthetic_activation(self, app_frontmost: bool) -> bool {
        self.synthetic_activation() && !app_frontmost
    }

    /// Flutter ignores `NSEvent.clickCount`, so background pointer events can
    /// use `clickCount = 0` (which never raises Z-order even when key) and keep
    /// synthetic activation steady across actions instead of toggling per click.
    pub fn steady_background_activation(self) -> bool {
        self == Toolkit::Flutter
    }

    pub fn background_zero_click_count(self) -> bool {
        self == Toolkit::Flutter
    }

    pub fn first_click_keys_window(self) -> bool {
        matches!(self, Toolkit::Flutter | Toolkit::Electron)
    }

    pub fn needs_keying_click(self, key_window: bool, app_frontmost: bool) -> bool {
        match self {
            Toolkit::Flutter => !key_window && app_frontmost,
            Toolkit::Electron => !app_frontmost,
            Toolkit::Chromium | Toolkit::AppKit => false,
        }
    }

    pub fn ax_text_reaches_app(self) -> bool {
        self != Toolkit::Flutter
    }

    pub fn tree_can_collapse(self) -> bool {
        self == Toolkit::Flutter
    }

    pub fn pauses_when_occluded(self) -> bool {
        self == Toolkit::Flutter
    }

    pub fn traits(self) -> Value {
        json!({
            "accessibility_ladder": self.ladder(),
            "synthetic_activation": self.synthetic_activation(),
            "first_click_keys_window": self.first_click_keys_window(),
            "pauses_when_occluded": self.pauses_when_occluded(),
            "ax_text_reaches_app": self.ax_text_reaches_app(),
            "hover": "unsupported_in_background",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Detected {
    pub toolkit: Toolkit,
    pub evidence: Vec<String>,
}

fn chromium_framework(frameworks: &Path) -> Option<String> {
    let entries = std::fs::read_dir(frameworks).ok()?;
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".framework"))
        .collect();
    names.sort();
    names.into_iter().find_map(|name| {
        ["Resources", "Versions/Current/Resources"]
            .into_iter()
            .map(|dir| format!("{dir}/{CHROMIUM_RESOURCE}"))
            .find(|inner| frameworks.join(&name).join(inner).is_file())
            .map(|inner| format!("Contents/Frameworks/<framework>/{inner}"))
    })
}

pub fn detect(bundle: Option<&Path>) -> Detected {
    let Some(bundle) = bundle else {
        return Detected {
            toolkit: Toolkit::AppKit,
            evidence: vec!["no app bundle".to_owned()],
        };
    };
    let frameworks = bundle.join("Contents/Frameworks");
    for (name, toolkit) in FINGERPRINTS {
        if frameworks.join(name).is_dir() {
            return Detected {
                toolkit,
                evidence: vec![format!("Contents/Frameworks/{name}")],
            };
        }
    }
    if let Some(found) = chromium_framework(&frameworks) {
        return Detected {
            toolkit: Toolkit::Chromium,
            evidence: vec![found],
        };
    }
    Detected {
        toolkit: Toolkit::AppKit,
        evidence: vec!["no toolkit framework under Contents/Frameworks".to_owned()],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle_with(dirs: &[&str], files: &[&str]) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        for dir in dirs {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        for file in files {
            let path = root.path().join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"").unwrap();
        }
        root
    }

    #[test]
    fn public_framework_fingerprints_name_the_toolkit() {
        let flutter = bundle_with(&["Contents/Frameworks/FlutterMacOS.framework"], &[]);
        let found = detect(Some(flutter.path()));
        assert_eq!(found.toolkit, Toolkit::Flutter);
        assert_eq!(
            found.evidence,
            ["Contents/Frameworks/FlutterMacOS.framework"]
        );
        let electron = bundle_with(&["Contents/Frameworks/Electron Framework.framework"], &[]);
        assert_eq!(detect(Some(electron.path())).toolkit, Toolkit::Electron);
        let cef = bundle_with(
            &["Contents/Frameworks/Chromium Embedded Framework.framework"],
            &[],
        );
        assert_eq!(detect(Some(cef.path())).toolkit, Toolkit::Chromium);
        let browser = bundle_with(
            &[],
            &[
                "Contents/Frameworks/Some Framework.framework/Versions/Current/Resources/chrome_100_percent.pak",
            ],
        );
        let found = detect(Some(browser.path()));
        assert_eq!(found.toolkit, Toolkit::Chromium);
        assert!(!found.evidence[0].contains("Some"), "{:?}", found.evidence);
        let plain = bundle_with(&["Contents/MacOS"], &[]);
        assert_eq!(detect(Some(plain.path())).toolkit, Toolkit::AppKit);
        assert_eq!(detect(None).toolkit, Toolkit::AppKit);
    }

    #[test]
    fn each_toolkit_says_what_it_needs() {
        assert_eq!(Toolkit::Flutter.ladder(), ["AXEnhancedUserInterface"]);
        assert_eq!(Toolkit::Chromium.ladder(), ["AXEnhancedUserInterface"]);
        assert_eq!(
            Toolkit::Electron.ladder(),
            ["AXManualAccessibility", "AXEnhancedUserInterface"]
        );
        assert!(Toolkit::AppKit.ladder().is_empty());
        assert!(Toolkit::Flutter.synthetic_activation());
        assert!(Toolkit::Flutter.steady_background_activation());
        assert!(Toolkit::Flutter.background_zero_click_count());
        assert!(Toolkit::Electron.synthetic_activation());
        assert!(!Toolkit::Electron.steady_background_activation());
        assert!(!Toolkit::Electron.background_zero_click_count());
        assert!(Toolkit::Electron.first_click_keys_window());
        assert!(!Toolkit::Chromium.synthetic_activation());
        assert!(Toolkit::Flutter.needs_keying_click(false, true));
        assert!(!Toolkit::Flutter.needs_keying_click(false, false));
        assert!(!Toolkit::Flutter.needs_keying_click(true, false));
        assert!(!Toolkit::Flutter.needs_keying_click(true, true));
        assert!(Toolkit::Electron.needs_keying_click(true, false));
        assert!(!Toolkit::Electron.needs_keying_click(true, true));
        assert!(!Toolkit::AppKit.needs_keying_click(false, false));
        assert!(!Toolkit::AppKit.synthetic_activation());
        assert_eq!(Toolkit::Flutter.traits()["pauses_when_occluded"], true);
        assert!(!Toolkit::Flutter.ax_text_reaches_app());
        assert!(Toolkit::Electron.ax_text_reaches_app());
        assert!(Toolkit::Flutter.tree_can_collapse());
        assert!(!Toolkit::Electron.tree_can_collapse());
        assert_eq!(Toolkit::Electron.as_str(), "electron");
    }
}
