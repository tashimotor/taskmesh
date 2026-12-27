//! Zed One Light and Dark palette tokens mapped onto `gpui-component`.

use std::rc::Rc;

use gpui_kit::component::{Theme, ThemeConfig, ThemeConfigColors, ThemeMode};
use gpui_kit::{App, Hsla, SharedString, WindowAppearance, rgb};

/// Exact color tokens for TaskTwine's Zed One Light and Dark palettes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskTwinePalette {
    pub mode: ThemeMode,
    pub bg: u32,
    pub surface: u32,
    pub elevated_surface: u32,
    pub element_bg: u32,
    pub element_hover: u32,
    pub border: u32,
    pub border_variant: u32,
    pub text: u32,
    pub text_muted: u32,
    pub text_subtle: u32,
    pub accent: u32,
    pub accent_hover: u32,
    pub accent_contrast: u32,
    pub status_ok: u32,
    pub status_ok_bg_alpha: u8,
    pub status_accent: u32,
    pub status_accent_bg: u32,
    pub status_accent_bg_alpha: u8,
    pub status_warn: u32,
    pub status_warn_bg_alpha: u8,
    pub status_err: u32,
    pub status_err_bg_alpha: u8,
    pub dot_inactive: u32,
    pub code_bg: u32,
}

pub const LIGHT_PALETTE: TaskTwinePalette = TaskTwinePalette {
    mode: ThemeMode::Light,
    bg: 0xfafafa,
    surface: 0xf4f4f5,
    elevated_surface: 0xffffff,
    element_bg: 0xececef,
    element_hover: 0xe4e4e7,
    border: 0xe4e4e7,
    border_variant: 0xd4d4d8,
    text: 0x18181b,
    text_muted: 0x52525b,
    text_subtle: 0x71717a,
    accent: 0x18181b,
    accent_hover: 0x27272a,
    accent_contrast: 0xfafafa,
    status_ok: 0x15803d,
    status_ok_bg_alpha: 10,
    status_accent: 0x6d28d9,
    status_accent_bg: 0x6d28d9,
    status_accent_bg_alpha: 8,
    status_warn: 0xb45309,
    status_warn_bg_alpha: 10,
    status_err: 0xb91c1c,
    status_err_bg_alpha: 10,
    dot_inactive: 0xd4d4d8,
    code_bg: 0xf0f0f2,
};

pub const DARK_PALETTE: TaskTwinePalette = TaskTwinePalette {
    mode: ThemeMode::Dark,
    bg: 0x111113,
    surface: 0x18181b,
    elevated_surface: 0x1f1f23,
    element_bg: 0x27272b,
    element_hover: 0x323238,
    border: 0x27272c,
    border_variant: 0x38383f,
    text: 0xececef,
    text_muted: 0xa1a1aa,
    text_subtle: 0x71717a,
    accent: 0xececef,
    accent_hover: 0xffffff,
    accent_contrast: 0x111113,
    status_ok: 0x4ade80,
    status_ok_bg_alpha: 12,
    status_accent: 0xc4b5fd,
    status_accent_bg: 0xa78bfa,
    status_accent_bg_alpha: 14,
    status_warn: 0xfbbf24,
    status_warn_bg_alpha: 14,
    status_err: 0xf87171,
    status_err_bg_alpha: 14,
    dot_inactive: 0x38383f,
    code_bg: 0x232327,
};

impl TaskTwinePalette {
    /// Formats a 24-bit RGB token as a lowercase `#rrggbb` hex string.
    pub fn hex(color: u32) -> String {
        format!("#{color:06x}")
    }

    fn hex_shared(color: u32) -> Option<SharedString> {
        Some(Self::hex(color).into())
    }

    fn color(hex: u32) -> Hsla {
        rgb(hex).into()
    }

    fn color_alpha(hex: u32, alpha_percent: u8) -> Hsla {
        Self::color(hex).opacity(f32::from(alpha_percent) / 100.0)
    }

    pub fn surface_color(self) -> Hsla {
        Self::color(self.surface)
    }

    pub fn elevated_surface_color(self) -> Hsla {
        Self::color(self.elevated_surface)
    }

    pub fn element_bg_color(self) -> Hsla {
        Self::color(self.element_bg)
    }

    pub fn element_hover_color(self) -> Hsla {
        Self::color(self.element_hover)
    }

    pub fn border_color(self) -> Hsla {
        Self::color(self.border)
    }

    pub fn border_variant_color(self) -> Hsla {
        Self::color(self.border_variant)
    }

    pub fn text_color(self) -> Hsla {
        Self::color(self.text)
    }

    pub fn text_muted_color(self) -> Hsla {
        Self::color(self.text_muted)
    }

    pub fn text_subtle_color(self) -> Hsla {
        Self::color(self.text_subtle)
    }

    #[allow(dead_code)]
    pub fn accent_color(self) -> Hsla {
        Self::color(self.accent)
    }

    #[allow(dead_code)]
    pub fn accent_contrast_color(self) -> Hsla {
        Self::color(self.accent_contrast)
    }

    pub fn status_ok_color(self) -> Hsla {
        Self::color(self.status_ok)
    }

    pub fn status_ok_bg_color(self) -> Hsla {
        Self::color_alpha(self.status_ok, self.status_ok_bg_alpha)
    }

    pub fn status_accent_color(self) -> Hsla {
        Self::color(self.status_accent)
    }

    pub fn status_accent_bg_color(self) -> Hsla {
        Self::color_alpha(self.status_accent_bg, self.status_accent_bg_alpha)
    }

    pub fn status_warn_color(self) -> Hsla {
        Self::color(self.status_warn)
    }

    pub fn status_warn_bg_color(self) -> Hsla {
        Self::color_alpha(self.status_warn, self.status_warn_bg_alpha)
    }

    pub fn status_err_color(self) -> Hsla {
        Self::color(self.status_err)
    }

    pub fn status_err_bg_color(self) -> Hsla {
        Self::color_alpha(self.status_err, self.status_err_bg_alpha)
    }

    pub fn dot_inactive_color(self) -> Hsla {
        Self::color(self.dot_inactive)
    }

    #[allow(dead_code)]
    pub fn code_bg_color(self) -> Hsla {
        Self::color(self.code_bg)
    }

    /// Converts this palette into a `gpui-component` [`ThemeConfig`].
    pub fn to_theme_config(self) -> ThemeConfig {
        let mut config = ThemeConfig::default();
        config.name = match self.mode {
            ThemeMode::Light => "TaskTwine Zed One Light".into(),
            ThemeMode::Dark => "TaskTwine Zed One Dark".into(),
        };
        config.mode = self.mode;
        config.font_family = Some(".SystemUIFont".into());
        config.font_size = Some(13.0);
        config.mono_font_size = Some(11.5);
        config.radius = Some(6);
        config.radius_lg = Some(10);
        config.shadow = Some(false);

        let mut colors = ThemeConfigColors::default();
        colors.background = Self::hex_shared(self.elevated_surface);
        colors.foreground = Self::hex_shared(self.text);
        colors.border = Self::hex_shared(self.border);
        colors.input = Self::hex_shared(self.border_variant);
        colors.ring = Self::hex_shared(self.border_variant);
        colors.muted = Self::hex_shared(self.element_bg);
        colors.muted_foreground = Self::hex_shared(self.text_muted);
        colors.accent = Self::hex_shared(self.element_bg);
        colors.accent_foreground = Self::hex_shared(self.text);
        colors.primary = Self::hex_shared(self.accent);
        colors.primary_hover = Self::hex_shared(self.accent_hover);
        colors.primary_active = Self::hex_shared(self.accent_hover);
        colors.primary_foreground = Self::hex_shared(self.accent_contrast);
        colors.secondary = Self::hex_shared(self.elevated_surface);
        colors.secondary_hover = Self::hex_shared(self.element_hover);
        colors.secondary_active = Self::hex_shared(self.element_bg);
        colors.secondary_foreground = Self::hex_shared(self.text);
        colors.popover = Self::hex_shared(self.elevated_surface);
        colors.popover_foreground = Self::hex_shared(self.text);
        colors.sidebar = Self::hex_shared(self.surface);
        colors.sidebar_border = Self::hex_shared(self.border);
        colors.sidebar_foreground = Self::hex_shared(self.text_muted);
        colors.sidebar_accent = Self::hex_shared(self.element_bg);
        colors.sidebar_accent_foreground = Self::hex_shared(self.text);
        colors.title_bar = Self::hex_shared(self.surface);
        colors.title_bar_border = Self::hex_shared(self.border);
        colors.status_bar = Self::hex_shared(self.surface);
        colors.status_bar_border = Self::hex_shared(self.border);
        colors.tab = Self::hex_shared(self.surface);
        colors.tab_bar = Self::hex_shared(self.surface);
        colors.tab_foreground = Self::hex_shared(self.text_muted);
        colors.tab_active = Self::hex_shared(self.elevated_surface);
        colors.tab_active_foreground = Self::hex_shared(self.text);
        colors.list = Self::hex_shared(self.elevated_surface);
        colors.list_hover = Self::hex_shared(self.element_bg);
        colors.list_active = Self::hex_shared(self.element_bg);
        colors.list_active_border = Self::hex_shared(self.border_variant);
        colors.success = Self::hex_shared(self.status_ok);
        colors.warning = Self::hex_shared(self.status_warn);
        colors.danger = Self::hex_shared(self.status_err);
        config.colors = colors;
        config
    }
}

/// Returns the TaskTwine palette matching a GPUI window appearance.
pub fn palette_for_appearance(appearance: WindowAppearance) -> TaskTwinePalette {
    match appearance {
        WindowAppearance::Dark | WindowAppearance::VibrantDark => DARK_PALETTE,
        WindowAppearance::Light | WindowAppearance::VibrantLight => LIGHT_PALETTE,
    }
}

/// Applies the TaskTwine Zed One theme matching `appearance` to the global `gpui-component` theme.
pub fn apply_theme(appearance: WindowAppearance, cx: &mut App) -> TaskTwinePalette {
    let palette = palette_for_appearance(appearance);
    let light_config = Rc::new(LIGHT_PALETTE.to_theme_config());
    let dark_config = Rc::new(DARK_PALETTE.to_theme_config());
    let active_config = if palette.mode.is_dark() {
        dark_config.clone()
    } else {
        light_config.clone()
    };

    Theme::update(cx, |theme| {
        theme.light_theme = light_config;
        theme.dark_theme = dark_config;
        theme.apply_config(&active_config);
    });

    palette
}

#[cfg(test)]
mod tests {
    use gpui_kit::WindowAppearance;
    use gpui_kit::component::ThemeMode;

    use super::{TaskTwinePalette, palette_for_appearance};

    #[test]
    fn palette_matches_zed_one_light_and_dark_hex_tokens() {
        let light = palette_for_appearance(WindowAppearance::Light);
        assert_eq!(light.mode, ThemeMode::Light);
        assert_eq!(TaskTwinePalette::hex(light.bg), "#fafafa");
        assert_eq!(TaskTwinePalette::hex(light.surface), "#f4f4f5");
        assert_eq!(TaskTwinePalette::hex(light.elevated_surface), "#ffffff");
        assert_eq!(TaskTwinePalette::hex(light.element_bg), "#ececef");
        assert_eq!(TaskTwinePalette::hex(light.element_hover), "#e4e4e7");
        assert_eq!(TaskTwinePalette::hex(light.border), "#e4e4e7");
        assert_eq!(TaskTwinePalette::hex(light.border_variant), "#d4d4d8");
        assert_eq!(TaskTwinePalette::hex(light.text), "#18181b");
        assert_eq!(TaskTwinePalette::hex(light.text_muted), "#52525b");
        assert_eq!(TaskTwinePalette::hex(light.text_subtle), "#71717a");
        assert_eq!(TaskTwinePalette::hex(light.accent), "#18181b");
        assert_eq!(TaskTwinePalette::hex(light.accent_hover), "#27272a");
        assert_eq!(TaskTwinePalette::hex(light.accent_contrast), "#fafafa");
        assert_eq!(TaskTwinePalette::hex(light.status_ok), "#15803d");
        assert_eq!(light.status_ok_bg_alpha, 10);
        assert_eq!(TaskTwinePalette::hex(light.status_accent), "#6d28d9");
        assert_eq!(TaskTwinePalette::hex(light.status_accent_bg), "#6d28d9");
        assert_eq!(light.status_accent_bg_alpha, 8);
        assert_eq!(TaskTwinePalette::hex(light.dot_inactive), "#d4d4d8");
        assert_eq!(TaskTwinePalette::hex(light.code_bg), "#f0f0f2");

        let dark = palette_for_appearance(WindowAppearance::Dark);
        assert_eq!(dark.mode, ThemeMode::Dark);
        assert_eq!(TaskTwinePalette::hex(dark.bg), "#111113");
        assert_eq!(TaskTwinePalette::hex(dark.surface), "#18181b");
        assert_eq!(TaskTwinePalette::hex(dark.elevated_surface), "#1f1f23");
        assert_eq!(TaskTwinePalette::hex(dark.element_bg), "#27272b");
        assert_eq!(TaskTwinePalette::hex(dark.element_hover), "#323238");
        assert_eq!(TaskTwinePalette::hex(dark.border), "#27272c");
        assert_eq!(TaskTwinePalette::hex(dark.border_variant), "#38383f");
        assert_eq!(TaskTwinePalette::hex(dark.text), "#ececef");
        assert_eq!(TaskTwinePalette::hex(dark.text_muted), "#a1a1aa");
        assert_eq!(TaskTwinePalette::hex(dark.text_subtle), "#71717a");
        assert_eq!(TaskTwinePalette::hex(dark.accent), "#ececef");
        assert_eq!(TaskTwinePalette::hex(dark.accent_hover), "#ffffff");
        assert_eq!(TaskTwinePalette::hex(dark.accent_contrast), "#111113");
        assert_eq!(TaskTwinePalette::hex(dark.status_ok), "#4ade80");
        assert_eq!(dark.status_ok_bg_alpha, 12);
        assert_eq!(TaskTwinePalette::hex(dark.status_accent), "#c4b5fd");
        assert_eq!(TaskTwinePalette::hex(dark.status_accent_bg), "#a78bfa");
        assert_eq!(dark.status_accent_bg_alpha, 14);
        assert_eq!(TaskTwinePalette::hex(dark.dot_inactive), "#38383f");
        assert_eq!(TaskTwinePalette::hex(dark.code_bg), "#232327");

        assert_eq!(palette_for_appearance(WindowAppearance::VibrantDark), dark);
        assert_eq!(
            palette_for_appearance(WindowAppearance::VibrantLight),
            light
        );
    }
}
