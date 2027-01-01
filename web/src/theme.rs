// Copyright 2026 OpenObserve Inc.
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// This program is distributed in the hope that it will be useful
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with this program.  If not, see <http://www.gnu.org/licenses/>.

//! Light, dark, or as the system has it. The styles follow `data-theme` of the page, which
//! `theme.js` sets before anything is drawn.

use leptos::prelude::*;

const KEY: &str = "theme";
const ATTRIBUTE: &str = "data-theme";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Theme {
    System,
    Light,
    Dark,
}

impl Theme {
    fn from_value(value: Option<&str>) -> Self {
        match value {
            Some("light") => Self::Light,
            Some("dark") => Self::Dark,
            _ => Self::System,
        }
    }

    fn value(self) -> Option<&'static str> {
        match self {
            Self::System => None,
            Self::Light => Some("light"),
            Self::Dark => Some("dark"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::System => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::System,
        }
    }

    fn current() -> Self {
        let root = document().document_element();
        Self::from_value(
            root.and_then(|root| root.get_attribute(ATTRIBUTE))
                .as_deref(),
        )
    }

    /// A browser can forbid to keep it. Then it holds until the page is loaded again.
    fn apply(self) {
        let root = document().document_element();
        let storage = window().local_storage().ok().flatten();
        if let Some(value) = self.value() {
            root.map(|root| root.set_attribute(ATTRIBUTE, value));
            storage.map(|storage| storage.set_item(KEY, value));
        } else {
            root.map(|root| root.remove_attribute(ATTRIBUTE));
            storage.map(|storage| storage.remove_item(KEY));
        }
    }
}

#[component]
pub fn ThemeButton() -> impl IntoView {
    let theme = RwSignal::new(Theme::current());
    let change = move |_| {
        let next = theme.get_untracked().next();
        next.apply();
        theme.set(next);
    };
    let title = move || format!("Change to {}", theme.get().next().name());
    view! {
        <button type="button" class="theme" title=title on:click=change>
            {move || format!("Theme: {}", theme.get().name())}
        </button>
    }
}

#[cfg(test)]
mod tests {
    use super::Theme::{self, Dark, Light, System};

    #[test]
    fn the_button_goes_through_all_themes() {
        assert_eq!(
            [System, Light, Dark].map(Theme::next),
            [Light, Dark, System]
        );
    }

    #[test]
    fn a_kept_theme_comes_back() {
        for theme in [System, Light, Dark] {
            assert_eq!(Theme::from_value(theme.value()), theme);
        }
        assert_eq!(Theme::from_value(Some("other")), System);
    }
}
