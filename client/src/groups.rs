//! App groups for `--only` / `--except`, e.g. `--only @dev,@browsers,Slack`.
//! Names are macOS app names as the Mac reports them, matched case-insensitively.
//! A trailing `*` matches a prefix ("Adobe*" covers "Adobe Photoshop 2026").

pub const GROUPS: &[(&str, &str, &[&str])] = &[
    ("browsers", "web browsers", &[
        "Safari", "Firefox", "Firefox Developer Edition", "Google Chrome", "Chromium", "Arc", "Brave Browser",
        "Microsoft Edge", "Zen", "Orion", "Vivaldi", "Opera", "DuckDuckGo",
    ]),
    ("dev", "editors, terminals and developer tools", &[
        "Zed", "Visual Studio Code", "Code", "Cursor", "Windsurf", "Xcode", "Nova", "Sublime Text", "Neovide",
        "IntelliJ IDEA", "PyCharm", "WebStorm", "GoLand", "RustRover", "CLion", "Rider", "Android Studio",
        "Ghostty", "iTerm2", "Terminal", "WezTerm", "kitty", "Alacritty", "Warp", "Rex",
        "Docker Desktop", "OrbStack", "Postman", "Insomnia", "TablePlus", "DBeaver", "Fork", "Tower", "GitHub Desktop",
        "Simulator",
    ]),
    ("chat", "messaging, mail and meetings", &[
        "Slack", "Discord", "Messages", "WhatsApp", "Telegram", "Signal", "Microsoft Teams", "zoom.us", "FaceTime",
        "Element", "Beeper", "Mail", "Spark", "Mimestream", "Superhuman", "Microsoft Outlook",
    ]),
    ("office", "documents, notes, planning", &[
        "Notes", "Pages", "Numbers", "Keynote", "Microsoft Word", "Microsoft Excel", "Microsoft PowerPoint",
        "Notion", "Obsidian", "Bear", "Craft", "Linear", "Things", "Todoist", "Calendar", "Fantastical", "Reminders",
        "Preview", "TextEdit", "PDF Expert",
    ]),
    ("design", "design, photo, video and audio", &[
        "Figma", "Sketch", "Pixelmator Pro", "Affinity*", "Adobe*", "Blender", "Final Cut Pro", "Logic Pro",
        "DaVinci Resolve", "Motion", "Photos",
    ]),
    ("media", "music and video players", &[
        "Music", "Spotify", "TV", "Podcasts", "IINA", "VLC", "QuickTime Player",
    ]),
    // Always hidden unless named explicitly: macOS chrome that is never useful as a tile.
    ("system", "macOS chrome, hidden by default", &[
        "Dock", "Control Center", "Notification Center", "Window Server", "WindowManager", "Spotlight",
        "SystemUIServer", "CursorUIViewService", "TextInputMenuAgent", "AutoFill", "Wallpaper", "loginwindow",
    ]),
];

fn matches(pattern: &str, app: &str) -> bool {
    let (p, a) = (pattern.to_lowercase(), app.to_lowercase());
    match p.strip_suffix('*') {
        Some(prefix) => a.starts_with(prefix),
        None => p == a,
    }
}

/// Expands `@group` entries; plain entries are app names.
fn expand(list: &[String]) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in list {
        match item.strip_prefix('@') {
            Some(g) => {
                let (_, _, apps) = GROUPS.iter().find(|(n, _, _)| n.eq_ignore_ascii_case(g))
                    .ok_or(format!("unknown group @{g} (see passover --groups)"))?;
                out.extend(apps.iter().map(|s| s.to_string()));
            }
            None => out.push(item.clone()),
        }
    }
    Ok(out)
}

pub struct Filter {
    only: Vec<String>,
    except: Vec<String>,
}

impl Filter {
    pub fn new(only: &[String], except: &[String]) -> Result<Self, String> {
        let mut except = expand(except)?;
        if only.is_empty() {
            except.extend(expand(&["@system".into()])?);
        }
        Ok(Self { only: expand(only)?, except })
    }

    pub fn wants(&self, app: &str) -> bool {
        (self.only.is_empty() || self.only.iter().any(|p| matches(p, app))) && !self.except.iter().any(|p| matches(p, app))
    }
}

pub fn print() {
    for (name, about, apps) in GROUPS {
        println!("@{name:<9} {about}\n           {}\n", apps.join(", "));
    }
    println!("examples:\n  passover MAC --only @dev,@browsers,Slack\n  passover MAC --except @chat,@media\n  passover MAC                  (every app except @system)");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters() {
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let f = Filter::new(&s(&["@dev", "slack"]), &[]).unwrap();
        assert!(f.wants("Zed") && f.wants("Slack") && !f.wants("Firefox"));
        let f = Filter::new(&[], &s(&["@chat"])).unwrap();
        assert!(f.wants("Firefox") && !f.wants("Slack") && !f.wants("Dock"));
        let f = Filter::new(&s(&["@design"]), &[]).unwrap();
        assert!(f.wants("Adobe Photoshop 2026"));
        assert!(Filter::new(&s(&["@nope"]), &[]).is_err());
    }
}
