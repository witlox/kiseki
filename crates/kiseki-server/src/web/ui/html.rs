//! The HTML of the web page. Text gets into it through [`Html::text`] alone, which escapes it.

use std::fmt::{Display, Write as _};

/// A piece of a page. Nobody outside this file can make one from a text that is not in the source
/// code, except with [`Html::text`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Html(String);

/// How something stands. It is shown with a sign and a word, not by the colour alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stands {
    Well,
    /// Look at it.
    Watch,
    Badly,
    /// It cannot be told.
    Unknown,
}

impl Html {
    /// What is in the source code.
    pub(crate) fn fixed(html: &'static str) -> Self {
        Self(html.to_owned())
    }

    /// Anything else. It is shown as it is, whatever is in it.
    pub(crate) fn text(said: impl Display) -> Self {
        let mut all = String::new();
        for letter in said.to_string().chars() {
            match letter {
                '&' => all.push_str("&amp;"),
                '<' => all.push_str("&lt;"),
                '>' => all.push_str("&gt;"),
                '"' => all.push_str("&quot;"),
                '\'' => all.push_str("&#39;"),
                _ => all.push(letter),
            }
        }
        Self(all)
    }

    /// `inside` in an element, which has a class unless that is empty.
    pub(crate) fn within(tag: &'static str, class: &'static str, inside: Self) -> Self {
        let class = match class {
            "" => String::new(),
            class => format!(" class=\"{class}\""),
        };
        Self([format!("<{tag}{class}>"), inside.0, format!("</{tag}>")].concat())
    }

    /// A sentence of its own.
    pub(crate) fn sentence(said: impl Display) -> Self {
        Self::within("p", "", Self::text(said))
    }

    pub(crate) fn heading(said: impl Display) -> Self {
        Self::within("h2", "", Self::text(said))
    }

    /// A command to copy.
    pub(crate) fn command(said: impl Display) -> Self {
        Self::within("code", "", Self::text(said))
    }

    pub(crate) fn stands(how: Stands, said: impl Display) -> Self {
        let (class, sign) = match how {
            Stands::Well => ("well", "\u{2713}\u{a0}"),
            Stands::Watch => ("watch", "!\u{a0}"),
            Stands::Badly => ("badly", "\u{2715}\u{a0}"),
            Stands::Unknown => ("unknown", "?\u{a0}"),
        };
        Self::within("span", class, Self::fixed(sign).and(Self::text(said)))
    }

    /// A link to another page of a cluster, which opens in its own tab.
    pub(crate) fn link(to: impl Display, said: impl Display) -> Self {
        let (to, said) = (Self::text(to).0, Self::text(said).0);
        Self(format!(
            "<a href=\"{to}\" target=\"_blank\" rel=\"noopener noreferrer\">{said}</a>"
        ))
    }

    /// How full something is, as a bar and a number.
    pub(crate) fn full(used: u64, total: u64) -> Self {
        let Some(percent) = (u128::from(used) * 100).checked_div(u128::from(total)) else {
            return Self::text("-");
        };
        let bar = percent.min(100);
        Self(format!(
            "<meter min=\"0\" max=\"100\" low=\"70\" high=\"85\" optimum=\"0\" value=\"{bar}\">\
             </meter>&nbsp;{percent}&nbsp;%"
        ))
    }

    /// A table, or the sentence `none` if it has no rows.
    pub(crate) fn table(heads: &[&'static str], rows: Vec<Vec<Self>>, none: &'static str) -> Self {
        if rows.is_empty() {
            return Self::sentence(none);
        }
        let mut all = String::from("<div class=\"wide\"><table><thead><tr>");
        for head in heads {
            let _ = write!(all, "<th scope=\"col\">{}</th>", Self::text(head).0);
        }
        all.push_str("</tr></thead><tbody>");
        for row in rows {
            debug_assert_eq!(row.len(), heads.len(), "{heads:?}");
            all.push_str("<tr>");
            for cell in row {
                let _ = write!(all, "<td>{}</td>", cell.0);
            }
            all.push_str("</tr>");
        }
        all.push_str("</tbody></table></div>");
        Self(all)
    }

    #[must_use]
    pub(crate) fn and(mut self, next: Self) -> Self {
        self.push(next);
        self
    }

    pub(crate) fn push(&mut self, next: Self) {
        self.0.extend([next.0]);
    }

    pub(crate) fn into_string(self) -> String {
        self.0
    }
}

impl FromIterator<Html> for Html {
    fn from_iter<I: IntoIterator<Item = Html>>(all: I) -> Self {
        Self(all.into_iter().map(|one| one.0).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::{Html, Stands};

    const BAD: &str = "<script>alert('x')</script>\" onload=\"y & z";

    #[test]
    fn whatever_is_shown_is_text() {
        let all = [
            Html::text(BAD),
            Html::sentence(BAD),
            Html::heading(BAD),
            Html::command(BAD),
            Html::stands(Stands::Badly, BAD),
            Html::link(BAD, BAD),
            Html::table(&["a"], vec![vec![Html::text(BAD)]], "none"),
        ];
        for one in all {
            let one = one.into_string();
            assert!(!one.contains("<script"), "{one}");
            assert!(!one.contains("\" onload=\""), "{one}");
            assert!(one.contains("&lt;script&gt;alert(&#39;x&#39;)"), "{one}");
            assert!(one.contains("&quot; onload=&quot;y &amp; z"), "{one}");
        }
    }

    #[test]
    fn a_bar_says_how_full() {
        let full = |used, total| Html::full(used, total).into_string();
        assert!(full(1, 4).ends_with("value=\"25\"></meter>&nbsp;25&nbsp;%"));
        assert!(full(5, 4).ends_with("value=\"100\"></meter>&nbsp;125&nbsp;%"));
        assert!(full(u64::MAX, u64::MAX).ends_with("&nbsp;100&nbsp;%"));
        assert_eq!(full(1, 0), "-");
    }
}
