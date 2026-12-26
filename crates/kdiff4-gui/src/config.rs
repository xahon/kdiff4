use std::io;
use std::path::{Path, PathBuf};

use kdiff4_protocol::{AiModel, Extractor, HeuristicOptions, OpenFiles};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const CONFIG_VERSION: u32 = 2;
pub const MIN_FONT_SIZE: f32 = 6.0;
pub const MAX_FONT_SIZE: f32 = 48.0;
pub const DEFAULT_FONT_SIZE: f32 = 13.0;
pub const MAX_CORNER_RADIUS: u8 = 12;
pub const DEFAULT_CORNER_RADIUS: u8 = 2;
pub const MAX_JUMP_CONTEXT_LINES: u8 = 20;
pub const DEFAULT_JUMP_CONTEXT_LINES: u8 = 12;
pub const MIN_SMOOTH_SCROLL_MS: u16 = 20;
pub const MAX_SMOOTH_SCROLL_MS: u16 = 1000;
pub const DEFAULT_SMOOTH_SCROLL_MS: u16 = 150;
pub const MIN_SCROLL_STEP_LINES: u8 = 1;
pub const MAX_SCROLL_STEP_LINES: u8 = 20;
pub const DEFAULT_SCROLL_STEP_LINES: u8 = 3;
pub const MIN_AUTOSCROLL_LINES_PER_SECOND: u8 = 1;
pub const MAX_AUTOSCROLL_LINES_PER_SECOND: u8 = 100;
pub const DEFAULT_DRAG_SCROLL_LINES_PER_SECOND: u8 = 8;
pub const DEFAULT_MIDDLE_SCROLL_LINES_PER_SECOND: u8 = 25;
/// A translucent yellow: text keeps its contrast on both themes.
pub const DEFAULT_CURRENT_REGION_COLOR: [u8; 4] = [255, 214, 0, 72];
pub const MAX_REGION_CORNER_RADIUS: u8 = 8;
pub const DEFAULT_REGION_CORNER_RADIUS: u8 = 2;
pub const MAX_OTHER_REGION_BORDER_PERCENT: u8 = 100;
pub const DEFAULT_OTHER_REGION_BORDER_PERCENT: u8 = 45;
/// Cyan, a color none of the documents, the red or the jumped-to region uses.
pub const DEFAULT_ALIGNMENT_COLOR: [u8; 4] = [0, 188, 212, 255];
pub const MAX_INSET_ARROW_GAP: u8 = 8;
pub const DEFAULT_INSET_ARROW_GAP: u8 = 1;
pub const MIN_STICKY_HEADER_LINES: u8 = 1;
pub const MAX_STICKY_HEADER_LINES: u8 = 10;
pub const DEFAULT_STICKY_HEADER_LINES: u8 = 3;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot read {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot parse {}: {source}", path.display())]
    Parse { path: PathBuf, source: toml::de::Error },
    #[error("cannot serialize the GUI config: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("cannot write {}: {source}", path.display())]
    Write { path: PathBuf, source: io::Error },
    #[error("cannot back up {}: {source}", path.display())]
    Backup { path: PathBuf, source: io::Error },
}

/// Contents of `gui.toml`. Missing keys take their defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GuiConfig {
    pub version: u32,
    pub view: ViewConfig,
    pub recent: RecentConfig,
    pub updates: UpdateConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<crate::window_placement::WindowPlacement>,
    /// The options the Heuristics Alignment window was last closed with. Its extractor is the one of the view settings.
    pub heuristics: HeuristicOptions,
    /// The tabs saved for reopening on the next argument-free launch when `view.restore_tabs` is on.
    pub tabs: TabsConfig,
}

impl Default for GuiConfig {
    fn default() -> Self {
        GuiConfig {
            version: CONFIG_VERSION,
            view: ViewConfig::default(),
            recent: RecentConfig::default(),
            updates: UpdateConfig::default(),
            window: None,
            heuristics: HeuristicOptions::default(),
            tabs: TabsConfig::default(),
        }
    }
}


/// The tabs to reopen when Kdiff4 launches without files while `view.restore_tabs` is on: those opened in the app, not the ones a command line waits for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TabsConfig {
    /// The files of every tab, in the order of the tab strip.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub open: Vec<OpenFiles>,
    /// The index in `open` of the tab that was active.
    pub active: usize,
}


/// Whether there are saved tabs to reopen on an argument-free launch (`view.restore_tabs` is on, or `force` is set for legacy v0.25.x update restarts).
pub fn has_tabs_to_restore(force: bool) -> bool {
    default_config_path().is_some_and(|path| has_tabs_to_restore_at(&path, force))
}


fn has_tabs_to_restore_at(path: &Path, force: bool) -> bool {
    load(path)
        .ok()
        .is_some_and(|config| (force || config.view.restore_tabs) && !config.tabs.open.is_empty())
}

pub const MAX_TAB_SIZE: u8 = 100;


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TabIndentation {
    Tabs,
    Spaces,
    Auto,
}


#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ViewConfig {
    /// Monospace font family of the panes; `None` is the built-in font.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    pub font_size: f32,
    pub font_hinting: bool,
    pub subpixel_positioning: bool,
    /// Rounding of widgets, menus, dialogs, panes and the window frame, in pixels.
    pub corner_radius: u8,
    pub show_line_numbers: bool,
    /// Highlight code tokens using the selected language.
    pub syntax_highlighting: bool,
    /// Pin enclosing declaration and block lines at the top of each scrolled pane.
    pub show_sticky_headers: bool,
    /// Maximum number of sticky header lines pinned at the top of a pane.
    pub sticky_header_lines: u8,
    /// The region gutters of the source panes. D's column of line origins is always shown.
    pub show_gutters: bool,
    /// D lines up with the source panes: every region gets the same rows in every pane, padded with void space.
    pub align_output: bool,
    pub tab_indentation: TabIndentation,
    pub tab_size: u8,
    /// The overview strip: the current line of every document, between the source panes and D.
    pub show_overview_strip: bool,
    /// The minimap: the whole document as a narrow column right of the panes, which scrolls them like a scroll bar.
    pub show_minimap: bool,
    /// Every pane scrolls on its own instead of with the others.
    pub independent_scroll: bool,
    /// A launch without files reopens the tabs of the last run instead of showing the Open dialog.
    pub restore_tabs: bool,
    /// Stop tab switching (Alt+Left/Right and Ctrl+Tab/Ctrl+Shift+Tab) at the first and last tab instead of wrapping around.
    pub stop_at_tab_ends: bool,
    /// Rows kept above a region that navigation jumps to.
    pub jump_context_lines: u8,
    /// Wheel scrolling and jumps glide to where they go instead of moving at once.
    pub smooth_scrolling: bool,
    /// How long a smooth scroll takes, in milliseconds.
    pub smooth_scroll_ms: u16,
    /// Lines one notch of the mouse wheel scrolls.
    pub scroll_step_lines: u8,
    /// Lines per second a selection drag scrolls with the pointer just past a pane's edge; it goes faster farther out.
    pub drag_scroll_lines_per_second: u8,
    /// Lines per second middle-button scrolling goes with the pointer 100 pixels from where the button went down.
    pub middle_scroll_lines_per_second: u8,
    /// RGBA background of the jumped-to region, void space included.
    pub current_region_color: [u8; 4],
    /// Rounding of the region boxes, in pixels.
    pub region_corner_radius: u8,
    /// Opacity of the borders of the regions other than the jumped-to one, in percent.
    pub other_region_border_percent: u8,
    /// RGBA of the alignment marks in the gutters of the source panes.
    pub alignment_color: [u8; 4],
    /// Pixels between the lines of the arrows that show where the hunks of an inset alignment were, left of the line numbers.
    pub inset_arrow_gap: u8,
    /// Previous and Next Difference also stop at the first region of every applied alignment.
    pub alignment_stops: bool,
    /// The parser Heuristics Alignment finds entities with.
    pub heuristic_extractor: Extractor,
    /// The selected local AI code model (7B by default, or 14B).
    pub ai_model: AiModel,
    pub theme: ThemeChoice,
    pub success_blink: SuccessBlinkConfig,
    pub light_colors: ThemeColors,
    pub dark_colors: ThemeColors,
    pub whitespace: WhitespaceConfig,
}

impl Default for ViewConfig {
    fn default() -> Self {
        ViewConfig {
            font_family: None,
            font_size: DEFAULT_FONT_SIZE,
            font_hinting: true,
            subpixel_positioning: true,
            corner_radius: DEFAULT_CORNER_RADIUS,
            show_line_numbers: true,
            syntax_highlighting: true,
            show_sticky_headers: true,
            sticky_header_lines: DEFAULT_STICKY_HEADER_LINES,
            show_gutters: true,
            align_output: false,
            tab_indentation: TabIndentation::Auto,
            tab_size: 4,
            show_overview_strip: true,
            show_minimap: true,
            independent_scroll: false,
            restore_tabs: false,
            stop_at_tab_ends: true,
            jump_context_lines: DEFAULT_JUMP_CONTEXT_LINES,
            smooth_scrolling: true,
            smooth_scroll_ms: DEFAULT_SMOOTH_SCROLL_MS,
            scroll_step_lines: DEFAULT_SCROLL_STEP_LINES,
            drag_scroll_lines_per_second: DEFAULT_DRAG_SCROLL_LINES_PER_SECOND,
            middle_scroll_lines_per_second: DEFAULT_MIDDLE_SCROLL_LINES_PER_SECOND,
            current_region_color: DEFAULT_CURRENT_REGION_COLOR,
            region_corner_radius: DEFAULT_REGION_CORNER_RADIUS,
            other_region_border_percent: DEFAULT_OTHER_REGION_BORDER_PERCENT,
            alignment_color: DEFAULT_ALIGNMENT_COLOR,
            inset_arrow_gap: DEFAULT_INSET_ARROW_GAP,
            alignment_stops: true,
            heuristic_extractor: Extractor::TreeSitter,
            ai_model: AiModel::default(),
            theme: ThemeChoice::System,
            success_blink: SuccessBlinkConfig::default(),
            light_colors: ThemeColors::default(),
            dark_colors: ThemeColors::default(),
            whitespace: WhitespaceConfig::default(),
        }
    }
}

impl ViewConfig {
    /// Brings out-of-range values from a hand-edited file back into range.
    pub fn sanitized(mut self) -> ViewConfig {
        self.font_size = if self.font_size.is_finite() {
            self.font_size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE)
        } else {
            DEFAULT_FONT_SIZE
        };
        self.tab_size = self.tab_size.clamp(1, MAX_TAB_SIZE);
        self.corner_radius = self.corner_radius.min(MAX_CORNER_RADIUS);
        self.jump_context_lines = self.jump_context_lines.min(MAX_JUMP_CONTEXT_LINES);
        self.smooth_scroll_ms = self.smooth_scroll_ms.clamp(MIN_SMOOTH_SCROLL_MS, MAX_SMOOTH_SCROLL_MS);
        self.success_blink.duration_ms = self.success_blink.duration_ms.max(1);
        self.scroll_step_lines = self.scroll_step_lines.clamp(MIN_SCROLL_STEP_LINES, MAX_SCROLL_STEP_LINES);
        self.drag_scroll_lines_per_second = self.drag_scroll_lines_per_second.clamp(MIN_AUTOSCROLL_LINES_PER_SECOND, MAX_AUTOSCROLL_LINES_PER_SECOND);
        self.middle_scroll_lines_per_second = self.middle_scroll_lines_per_second.clamp(MIN_AUTOSCROLL_LINES_PER_SECOND, MAX_AUTOSCROLL_LINES_PER_SECOND);
        self.region_corner_radius = self.region_corner_radius.min(MAX_REGION_CORNER_RADIUS);
        self.other_region_border_percent = self.other_region_border_percent.min(MAX_OTHER_REGION_BORDER_PERCENT);
        self.inset_arrow_gap = self.inset_arrow_gap.min(MAX_INSET_ARROW_GAP);
        self.sticky_header_lines = self.sticky_header_lines.clamp(MIN_STICKY_HEADER_LINES, MAX_STICKY_HEADER_LINES);
        if self.font_family.as_deref().is_some_and(|family| family.trim().is_empty()) {
            self.font_family = None;
        }
        self
    }

    /// The color overrides of the light or the dark theme.
    pub fn colors(&self, dark: bool) -> &ThemeColors {
        if dark { &self.dark_colors } else { &self.light_colors }
    }

    pub fn colors_mut(&mut self, dark: bool) -> &mut ThemeColors {
        if dark { &mut self.dark_colors } else { &mut self.light_colors }
    }
}


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SuccessBlinkConfig {
    pub enabled: bool,
    pub color: [u8; 3],
    pub alpha: u8,
    pub duration_ms: u16,
}


impl Default for SuccessBlinkConfig {
    fn default() -> Self {
        Self { enabled: true, color: [163, 255, 177], alpha: 45, duration_ms: 300 }
    }
}


/// The theme the GUI uses; `System` follows the operating system.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeChoice {
    Light,
    Dark,
    #[default]
    System,
}

/// Colors the user picked for one theme, as sRGB; `None` keeps the theme's own color.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeColors {
    /// Text of menus, dialogs, buttons and labels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui_text: Option<[u8; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bottom_switch_tint: Option<[u8; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bottom_switch_outline: Option<[u8; 3]>,
    /// Text in the panes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane_text: Option<[u8; 3]>,
    /// The color of document A: its pane header, gutter blocks and char-diff fill in the other panes. The fills are derived from it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_a: Option<[u8; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_b: Option<[u8; 3]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub document_c: Option<[u8; 3]>,
    /// The red of text and gutter blocks that differ from every other document, and of the `<Merge Conflict>` marker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub red: Option<[u8; 3]>,
    /// The Fold Ellipsis of folded code and the button of a fold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fold_ellipsis: Option<[u8; 3]>,
}

/// Which whitespace the panes mark. Each kind shows only while `render` is on too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WhitespaceConfig {
    pub render: bool,
    pub spaces: bool,
    pub tabs: bool,
    /// The line feed that ends a line, alone or after a carriage return.
    pub line_feeds: bool,
    /// A carriage return, ending a line or inside one.
    pub carriage_returns: bool,
    /// Non-breaking and other Unicode spaces.
    pub other: bool,
}

impl Default for WhitespaceConfig {
    fn default() -> Self {
        WhitespaceConfig {
            render: true,
            spaces: true,
            tabs: true,
            line_feeds: true,
            carriage_returns: true,
            other: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecentConfig {
    /// Directory of the last file confirmed in a file dialog.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_dir: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    /// Look for a newer release when the program starts, at most once a day.
    pub check_automatically: bool,
    /// Unix time of the last automatic check; 0 when none ran yet.
    pub last_check_unix: u64,
    /// A release the user chose to skip; automatic checks stay quiet about it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_version: Option<String>,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        UpdateConfig {
            check_automatically: true,
            last_check_unix: 0,
            skipped_version: None,
        }
    }
}


pub fn default_config_path() -> Option<PathBuf> {
    // Tests must never read or overwrite the user's own settings.
    if cfg!(test) {
        return None;
    }
    dirs::config_dir().map(|dir| dir.join("kdiff4").join("gui.toml"))
}

/// Result of loading `gui.toml`, including whether an older schema version was migrated.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedConfig {
    pub config: GuiConfig,
    pub migrated: bool,
}


fn migrate(config: &mut GuiConfig) -> bool {
    if config.version >= CONFIG_VERSION {
        return false;
    }
    if config.version < 2 {
        // Kdiff4 <= v0.24 wrote `restore_tabs = true` as the version 1 default; version 2 defaults it to off.
        config.view.restore_tabs = false;
    }
    config.version = CONFIG_VERSION;
    true
}


/// A missing file gives the defaults. Older schema versions are upgraded in memory and reported via `migrated`.
pub fn load_with_status(path: &Path) -> Result<LoadedConfig, ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(LoadedConfig { config: GuiConfig::default(), migrated: false }),
        Err(source) => return Err(ConfigError::Read { path: path.to_path_buf(), source }),
    };
    let mut config: GuiConfig = toml::from_str(&text).map_err(|source| ConfigError::Parse { path: path.to_path_buf(), source })?;
    let migrated = migrate(&mut config);
    config.view = config.view.sanitized();
    Ok(LoadedConfig { config, migrated })
}


/// A missing file gives the defaults.
pub fn load(path: &Path) -> Result<GuiConfig, ConfigError> {
    load_with_status(path).map(|loaded| loaded.config)
}

/// Renames a file that failed to parse to `<name>.bak`, so saving settings doesn't destroy it.
pub fn back_up_broken(path: &Path) -> Result<(), ConfigError> {
    if !path.exists() {
        return Ok(());
    }
    let mut backup_name = path.file_name().unwrap_or_default().to_os_string();
    backup_name.push(".bak");
    std::fs::rename(path, path.with_file_name(backup_name)).map_err(|source| ConfigError::Backup { path: path.to_path_buf(), source })
}

/// Command that opens `path` with the system's default handler for its file type.
pub fn open_command(path: &Path) -> std::process::Command {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let mut command = std::process::Command::new(program);
    command.arg(path);
    command
}

/// Writes atomically: a temp file next to `path`, then a rename over it. A symbolic link to a file, as a dotfiles manager makes, stays one: the file it points to is replaced.
pub fn save(path: &Path, config: &GuiConfig) -> Result<(), ConfigError> {
    let text = toml::to_string(config)?;
    let write_error = |source| ConfigError::Write { path: path.to_path_buf(), source };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(write_error)?;
    }
    let is_link = std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink());
    let target = if is_link { std::fs::canonicalize(path).ok() } else { None }.unwrap_or_else(|| path.to_path_buf());
    let mut temp_name = target.file_name().unwrap_or_default().to_os_string();
    temp_name.push(".tmp");
    let temp_path = target.with_file_name(temp_name);
    if let Err(source) = std::fs::write(&temp_path, text).and_then(|()| std::fs::rename(&temp_path, &target)) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(write_error(source));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("kdiff4-gui-config-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn open_command_passes_path_as_single_argument() {
        let path = PathBuf::from("C:/some dir/gui.toml");
        let command = open_command(&path);
        let expected = if cfg!(windows) {
            "explorer"
        } else if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        assert_eq!(command.get_program(), expected);
        assert_eq!(command.get_args().collect::<Vec<_>>(), vec![path.as_os_str()]);
    }

    #[test]
    fn updates_default_to_automatic_checks() {
        let updates = GuiConfig::default().updates;
        assert!(updates.check_automatically);
        assert_eq!(updates.last_check_unix, 0);
        assert_eq!(updates.skipped_version, None);
    }

    #[test]
    fn tests_have_no_config_file_of_the_user_to_overwrite() {
        assert_eq!(default_config_path(), None);
        assert!(!has_tabs_to_restore(false));
        assert!(!has_tabs_to_restore(true));
    }

    #[test]
    fn tabs_round_trip_and_restore_tabs_defaults_to_off() {
        let dir = temp_dir("tabs");
        let path = dir.join("gui.toml");
        let mut config = GuiConfig::default();
        assert!(!config.view.restore_tabs && config.view.stop_at_tab_ends && config.tabs.open.is_empty());
        save(&path, &config).unwrap();
        assert_eq!(load(&path).unwrap().tabs, TabsConfig::default());
        let labels = kdiff4_protocol::Labels { a: Some("Base".to_string()), b: None, c: Some("Theirs".to_string()) };
        config.tabs.open = vec![
            OpenFiles { a: "C:\\work\\a.txt".into(), b: "b.txt".into(), c: None, output: None, labels: kdiff4_protocol::Labels::default(), allow_missing: Vec::new() },
            OpenFiles { a: "base.rs".into(), b: "left.rs".into(), c: Some("right.rs".into()), output: Some("out dir/out.rs".into()), labels, allow_missing: Vec::new() },
        ];
        config.tabs.active = 1;
        config.view.restore_tabs = true;
        config.view.stop_at_tab_ends = false;
        save(&path, &config).unwrap();
        let loaded = load(&path).unwrap();
        assert_eq!(loaded.tabs, config.tabs);
        assert!(loaded.view.restore_tabs);
        assert!(!loaded.view.stop_at_tab_ends);
    }


    #[test]
    fn restore_tabs_defaults_to_off_when_missing_from_toml() {
        let dir = temp_dir("restore-tabs-missing");
        let path = dir.join("gui.toml");
        fs::write(&path, "version = 1\n[view]\nstop_at_tab_ends = false\n").unwrap();
        let loaded = load(&path).unwrap();
        assert!(!loaded.view.restore_tabs);
        assert!(!loaded.view.stop_at_tab_ends);
    }


    #[test]
    fn version_1_config_migrates_restore_tabs_to_off_while_version_2_preserves_it() {
        let dir = temp_dir("migrate-v1-restore-tabs");
        let path = dir.join("gui.toml");
        let mut v1 = GuiConfig::default();
        v1.version = 1;
        v1.view.restore_tabs = true;
        v1.view.stop_at_tab_ends = false;
        v1.tabs.open = vec![OpenFiles {
            a: "a.txt".into(),
            b: "b.txt".into(),
            c: None,
            output: None,
            labels: kdiff4_protocol::Labels::default(),
            allow_missing: Vec::new(),
        }];
        save(&path, &v1).unwrap();
        let loaded = load_with_status(&path).unwrap();
        assert!(loaded.migrated);
        assert_eq!(loaded.config.version, CONFIG_VERSION);
        assert!(!loaded.config.view.restore_tabs, "stale v1 default must be reset to off");
        assert!(!loaded.config.view.stop_at_tab_ends, "unrelated settings must be kept");
        assert_eq!(loaded.config.tabs.open.len(), 1, "saved tabs stay readable for legacy forced update restarts");
        assert!(!has_tabs_to_restore_at(&path, false), "normal launch must not restore migrated v1 tabs");
        assert!(has_tabs_to_restore_at(&path, true), "legacy v0.25.x forced update restart still works");

        let mut v2 = loaded.config;
        v2.view.restore_tabs = true;
        save(&path, &v2).unwrap();
        let reloaded = load_with_status(&path).unwrap();
        assert!(!reloaded.migrated);
        assert_eq!(reloaded.config.version, CONFIG_VERSION);
        assert!(reloaded.config.view.restore_tabs, "explicit v2 opt-in must be preserved");
        assert!(has_tabs_to_restore_at(&path, false));
    }

    #[test]
    fn updates_round_trip() {
        let dir = temp_dir("updates");
        let path = dir.join("gui.toml");
        let mut config = GuiConfig::default();
        config.updates.check_automatically = false;
        config.updates.last_check_unix = 1_700_000_000;
        config.updates.skipped_version = Some("0.3.0".to_string());
        save(&path, &config).unwrap();
        assert_eq!(load(&path).unwrap().updates, config.updates);
    }

    #[test]
    fn file_without_updates_section_keeps_automatic_checks_on() {
        let dir = temp_dir("updates-missing");
        let path = dir.join("gui.toml");
        fs::write(&path, "version = 1
[recent]
last_dir = \"x\"
").unwrap();
        assert!(load(&path).unwrap().updates.check_automatically);
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = temp_dir("missing");
        assert_eq!(load(&dir.join("gui.toml")).unwrap(), GuiConfig::default());
    }

    #[test]
    fn main_window_placement_round_trips() {
        let dir = temp_dir("window-placement");
        let path = dir.join("gui.toml");
        fs::write(&path, "version = 1\n").unwrap();
        let mut config = load(&path).unwrap();
        assert_eq!(config.window, None);
        config.window = Some(crate::window_placement::WindowPlacement {
            position: Some([-1400, 50]),
            monitor: Some([-1920, 0]),
            size: [900.0, 700.0],
            maximized: true,
            minimized: true,
        });
        save(&path, &config).unwrap();
        assert_eq!(load(&path).unwrap().window, config.window);
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = temp_dir("round-trip");
        let path = dir.join("nested").join("gui.toml");
        let mut config = GuiConfig::default();
        config.recent.last_dir = Some(PathBuf::from("C:/some/dir"));
        config.view = ViewConfig {
            font_family: Some("Consolas".to_string()),
            font_size: 15.5,
            font_hinting: false,
            subpixel_positioning: false,
            corner_radius: 0,
            show_line_numbers: false,
            syntax_highlighting: false,
            show_sticky_headers: false,
            sticky_header_lines: 6,
            show_gutters: false,
            align_output: true,
            tab_indentation: TabIndentation::Auto,
            tab_size: 3,
            show_overview_strip: false,
            show_minimap: false,
            independent_scroll: true,
            restore_tabs: true,
            stop_at_tab_ends: false,
            jump_context_lines: 7,
            smooth_scrolling: false,
            smooth_scroll_ms: 400,
            scroll_step_lines: 5,
            drag_scroll_lines_per_second: 12,
            middle_scroll_lines_per_second: 40,
            current_region_color: [1, 2, 3, 4],
            region_corner_radius: 4,
            other_region_border_percent: 30,
            alignment_color: [9, 8, 7, 6],
            inset_arrow_gap: 3,
            alignment_stops: false,
            heuristic_extractor: Extractor::TreeSitter,
            ai_model: AiModel::default(),
            theme: ThemeChoice::System,
            success_blink: SuccessBlinkConfig { enabled: false, color: [20, 150, 25], alpha: 120, duration_ms: 750 },
            light_colors: ThemeColors {
                ui_text: Some([1, 2, 3]),
                bottom_switch_tint: Some([220, 230, 240]),
                bottom_switch_outline: Some([150, 160, 170]),
                pane_text: None,
                document_a: Some([4, 5, 6]),
                document_b: None,
                document_c: Some([7, 8, 9]),
                red: Some([10, 11, 12]),
                fold_ellipsis: Some([16, 17, 18]),
            },
            dark_colors: ThemeColors {
                ui_text: None,
                bottom_switch_tint: Some([30, 40, 50]),
                bottom_switch_outline: None,
                pane_text: Some([250, 251, 252]),
                document_a: None,
                document_b: Some([13, 14, 15]),
                document_c: None,
                red: None,
                fold_ellipsis: None,
            },
            whitespace: WhitespaceConfig {
                render: true,
                spaces: false,
                tabs: true,
                line_feeds: false,
                carriage_returns: true,
                other: false,
            },
        };
        save(&path, &config).unwrap();
        assert_eq!(load(&path).unwrap(), config);
        assert!(!dir.join("nested").join("gui.toml.tmp").exists());
    }

    #[test]
    fn save_replaces_existing_file() {
        let dir = temp_dir("replace");
        let path = dir.join("gui.toml");
        fs::write(&path, "version = 1\n[recent]\nlast_dir = \"old\"\n").unwrap();
        let mut config = GuiConfig::default();
        config.recent.last_dir = Some(PathBuf::from("new"));
        save(&path, &config).unwrap();
        assert_eq!(load(&path).unwrap().recent.last_dir, Some(PathBuf::from("new")));
    }

    #[test]
    fn failed_save_leaves_no_temp_file() {
        let dir = temp_dir("failed-save");
        let path = dir.join("gui.toml");
        fs::create_dir_all(path.join("occupied")).unwrap();
        assert!(matches!(save(&path, &GuiConfig::default()), Err(ConfigError::Write { .. })));
        assert!(path.join("occupied").exists());
        assert!(!dir.join("gui.toml.tmp").exists());
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_a_symbolic_link() {
        let dir = temp_dir("symlink");
        let file = dir.join("dotfiles.toml");
        let link = dir.join("gui.toml");
        save(&file, &GuiConfig::default()).unwrap();
        std::os::unix::fs::symlink("dotfiles.toml", &link).unwrap();
        let mut config = GuiConfig::default();
        config.recent.last_dir = Some(PathBuf::from("new"));
        save(&link, &config).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(load(&file).unwrap().recent.last_dir, Some(PathBuf::from("new")));
    }

    #[test]
    fn overview_strip_is_shown_unless_turned_off() {
        let dir = temp_dir("overview-strip");
        let path = dir.join("gui.toml");
        fs::write(
            &path,
            "[view]
font_size = 14.0
",
        )
        .unwrap();
        assert!(load(&path).unwrap().view.show_overview_strip);
        fs::write(
            &path,
            "[view]
show_overview_strip = false
",
        )
        .unwrap();
        assert!(!load(&path).unwrap().view.show_overview_strip);
    }

    #[test]
    fn sticky_headers_defaults_and_sanitization() {
        let defaults = ViewConfig::default();
        assert!(defaults.show_sticky_headers);
        assert_eq!(defaults.sticky_header_lines, 3);
        let dir = temp_dir("sticky-headers");
        let path = dir.join("gui.toml");
        fs::write(&path, "[view]\nsticky_header_lines = 0\n").unwrap();
        assert_eq!(load(&path).unwrap().view.sticky_header_lines, MIN_STICKY_HEADER_LINES);
        fs::write(&path, "[view]\nsticky_header_lines = 99\n").unwrap();
        assert_eq!(load(&path).unwrap().view.sticky_header_lines, MAX_STICKY_HEADER_LINES);
        fs::write(&path, "[view]\nshow_sticky_headers = false\nsticky_header_lines = 5\n").unwrap();
        let loaded = load(&path).unwrap().view;
        assert!(!loaded.show_sticky_headers);
        assert_eq!(loaded.sticky_header_lines, 5);
    }

    #[test]
    fn missing_keys_take_defaults_and_unknown_keys_are_ignored() {
        let dir = temp_dir("partial");
        let path = dir.join("gui.toml");
        fs::write(&path, "future_key = 3\n[recent]\n").unwrap();
        assert_eq!(load(&path).unwrap(), GuiConfig::default());
    }


    #[test]
    fn success_blink_uses_the_new_defaults_for_missing_values() {
        let dir = temp_dir("success-blink");
        let path = dir.join("gui.toml");
        fs::write(&path, "[view.success_blink]\nenabled = false\n").unwrap();
        let blink = load(&path).unwrap().view.success_blink;
        assert!(!blink.enabled);
        assert_eq!(blink.alpha, 45);
        assert_eq!(blink.duration_ms, 300);
    }

    #[test]
    fn alignment_keys_default_to_cyan_with_stops_and_load_from_toml() {
        let defaults = ViewConfig::default();
        assert_eq!(defaults.alignment_color, DEFAULT_ALIGNMENT_COLOR);
        assert!(defaults.alignment_stops);
        assert_eq!(defaults.inset_arrow_gap, DEFAULT_INSET_ARROW_GAP);
        let dir = temp_dir("alignment");
        let path = dir.join("gui.toml");
        fs::write(&path, "[view]\nalignment_color = [1, 2, 3, 4]\nalignment_stops = false\n").unwrap();
        let view = load(&path).unwrap().view;
        assert_eq!((view.alignment_color, view.alignment_stops), ([1, 2, 3, 4], false));
    }

    #[test]
    fn view_values_out_of_range_are_sanitized() {
        let dir = temp_dir("sanitize");
        let path = dir.join("gui.toml");
        fs::write(&path, "[view]\nfont_family = \"  \"\nfont_size = 500.0\ncorner_radius = 200\njump_context_lines = 99\nsmooth_scroll_ms = 9999\nscroll_step_lines = 0\ndrag_scroll_lines_per_second = 0\nmiddle_scroll_lines_per_second = 250\nregion_corner_radius = 50\nother_region_border_percent = 250\ninset_arrow_gap = 99\n").unwrap();
        let view = load(&path).unwrap().view;
        assert_eq!(view.font_family, None);
        assert_eq!(view.region_corner_radius, MAX_REGION_CORNER_RADIUS);
        assert_eq!(view.other_region_border_percent, MAX_OTHER_REGION_BORDER_PERCENT);
        assert_eq!(view.inset_arrow_gap, MAX_INSET_ARROW_GAP);
        assert_eq!(view.corner_radius, MAX_CORNER_RADIUS);
        assert_eq!(view.jump_context_lines, MAX_JUMP_CONTEXT_LINES);
        assert_eq!((view.smooth_scroll_ms, view.scroll_step_lines), (MAX_SMOOTH_SCROLL_MS, MIN_SCROLL_STEP_LINES));
        assert_eq!((view.drag_scroll_lines_per_second, view.middle_scroll_lines_per_second), (MIN_AUTOSCROLL_LINES_PER_SECOND, MAX_AUTOSCROLL_LINES_PER_SECOND));

        assert_eq!(view.font_size, MAX_FONT_SIZE);
        let tiny = ViewConfig {
            font_size: 1.0,
            ..ViewConfig::default()
        }
        .sanitized();
        assert_eq!(tiny.font_size, MIN_FONT_SIZE);
        let nan = ViewConfig {
            font_size: f32::NAN,
            ..ViewConfig::default()
        }
        .sanitized();
        assert_eq!(nan.font_size, DEFAULT_FONT_SIZE);
    }

    #[test]
    fn appearance_and_whitespace_keys_load_from_toml() {
        let dir = temp_dir("appearance");
        let path = dir.join("gui.toml");
        fs::write(
            &path,
            "[view]\ntheme = \"dark\"\n[view.dark_colors]\npane_text = [10, 20, 30]\n[view.whitespace]\ntabs = false\n",
        )
        .unwrap();
        let view = load(&path).unwrap().view;
        assert_eq!(view.theme, ThemeChoice::Dark);
        assert_eq!(
            view.dark_colors,
            ThemeColors {
                pane_text: Some([10, 20, 30]),
                ..ThemeColors::default()
            }
        );
        assert_eq!(view.light_colors, ThemeColors::default());
        assert_eq!(
            view.whitespace,
            WhitespaceConfig {
                tabs: false,
                ..WhitespaceConfig::default()
            }
        );
    }

    #[test]
    fn whitespace_is_rendered_by_default() {
        let whitespace = ViewConfig::default().whitespace;
        assert!(whitespace.render && whitespace.spaces && whitespace.tabs && whitespace.line_feeds && whitespace.carriage_returns && whitespace.other);
    }

    #[test]
    fn colors_pick_the_theme() {
        let mut view = ViewConfig::default();
        view.colors_mut(true).ui_text = Some([9, 9, 9]);
        assert_eq!(view.colors(true).ui_text, Some([9, 9, 9]));
        assert_eq!(view.colors(false).ui_text, None);
    }

    #[test]
    fn document_and_red_colors_are_read_per_theme_and_the_old_char_diff_red_is_ignored() {
        let dir = temp_dir("document-colors");
        let path = dir.join("gui.toml");
        fs::write(
            &path,
            "[view]\nchar_diff_red = [1, 2, 3]\n[view.light_colors]\ndocument_a = [10, 20, 30]\nred = [200, 0, 0]\n[view.dark_colors]\ndocument_c = [40, 50, 60]\n",
        )
        .unwrap();
        let view = load(&path).unwrap().view;
        assert_eq!(
            view.light_colors,
            ThemeColors {
                document_a: Some([10, 20, 30]),
                red: Some([200, 0, 0]),
                ..ThemeColors::default()
            }
        );
        assert_eq!(
            view.dark_colors,
            ThemeColors {
                document_c: Some([40, 50, 60]),
                ..ThemeColors::default()
            }
        );
    }

    #[test]
    fn back_up_broken_renames_file() {
        let dir = temp_dir("backup");
        let path = dir.join("gui.toml");
        back_up_broken(&path).unwrap();
        fs::write(&path, "[recent\n").unwrap();
        back_up_broken(&path).unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read_to_string(dir.join("gui.toml.bak")).unwrap(), "[recent\n");
    }

    #[test]
    fn broken_file_is_a_parse_error() {
        let dir = temp_dir("broken");
        let path = dir.join("gui.toml");
        fs::write(&path, "[recent\n").unwrap();
        assert!(matches!(load(&path), Err(ConfigError::Parse { .. })));
    }
}
