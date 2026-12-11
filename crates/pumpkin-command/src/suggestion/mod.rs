pub mod provider;
pub mod suggestions;

use pumpkin_util::text::TextComponent;
use std::fmt::Debug;
use std::hash::Hash;

use crate::context::string_range::StringRange;

/// A structure that describes the text of a suggestion.
/// It's actual value can either be a [`String`], or an [`i32`].
///
/// Use the [`new`] method to create new [`SuggestionText`]s.
///
/// If you want to use an `i32` for a suggestion's text,
/// go with [`SuggestionText::Integer`]. In all other cases,
/// go with [`SuggestionText::Text`].
///
/// # Invariant
/// A [`SuggestionText::Text`] **shall not exist** if it can instead
/// be fully expressed as a [`SuggestionText::Integer`] (no leading zeros).
/// This is important to establish proper ordering.
/// ```
/// use pumpkin_command::suggestion::SuggestionText;
///
/// let five_suggestion_1 = SuggestionText::new(5);
/// let five_suggestion_2 = SuggestionText::new("5");
/// let zero_five_suggestion = SuggestionText::new("05");
///
/// // `five_suggestion_1` and `five_suggestion_2`
/// // are both instances of `SuggestionText::Integer`,
/// // as guaranteed by the invariant, both having
/// // the same integer `5`.
/// assert_eq!(five_suggestion_1, five_suggestion_2);
///
/// // `zero_five_suggestion` contains a leading zero,
/// // and hence does not have an integer representing it
/// // fully, so it is an instance of `SuggestionText::Text`.
/// assert_ne!(five_suggestion_1, zero_five_suggestion);
/// ```
/// Violating this invariant is a logic error.
///
/// [`new`]: SuggestionText::new
#[derive(Debug, Clone)]
pub enum SuggestionText {
    /// The normal one to use. Stores a [`String`].
    Text(String),

    /// The one to use for integral suggestions. Stores an [`i32`].
    /// Note that a cached [`String`] is stored inside this value
    /// so that [`String`] allocations don't occur when this object is compared.
    Integer { cached_text: String, value: i32 },
}

impl From<String> for SuggestionText {
    fn from(text: String) -> Self {
        if let Ok(integer) = text.parse::<i32>()
            && integer.to_string() == text
        {
            Self::Integer {
                cached_text: text,
                value: integer,
            }
        } else {
            Self::Text(text)
        }
    }
}

impl From<&str> for SuggestionText {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl From<i32> for SuggestionText {
    fn from(text: i32) -> Self {
        Self::Integer {
            cached_text: text.to_string(),
            value: text,
        }
    }
}

impl SuggestionText {
    /// Provides the internally cached text: this is important so that
    /// we don't allocate a new string every time we want to
    /// compare two [`SuggestionText`]s.
    #[must_use]
    pub const fn cached_text(&self) -> &String {
        match self {
            Self::Text(text) => text,
            Self::Integer { cached_text, .. } => cached_text,
        }
    }

    /// Creates a new [`SuggestionText`] from a usable value.
    /// This value can be a `&str`, a [`String`], or an `i32`.
    pub fn new(value: impl Into<Self>) -> Self {
        value.into()
    }
}

impl Eq for SuggestionText {}
impl PartialEq for SuggestionText {
    fn eq(&self, other: &Self) -> bool {
        self.cached_text() == other.cached_text()
    }
}

impl Hash for SuggestionText {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.cached_text().hash(state);
    }
}

/// A structure that describes a suggestion
/// that may be applied to a string or
/// expanded using a command and range.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Suggestion {
    pub range: StringRange,
    pub text: SuggestionText,
    pub tooltip: Option<TextComponent>,
}

impl Suggestion {
    /// Constructs a [`Suggestion`] from its range and text (which can either be a
    /// [`String`] or an [`i32`]).
    #[must_use]
    pub fn without_tooltip<T>(range: StringRange, text: T) -> Self
    where
        T: Into<SuggestionText>,
    {
        Self {
            range,
            text: text.into(),
            tooltip: None,
        }
    }

    /// Constructs a [`Suggestion`] from its range, text (which can either be a
    /// [`String`] or an [`i32`]), and a tooltip component.
    #[must_use]
    pub fn with_tooltip<T>(range: StringRange, text: T, tooltip: TextComponent) -> Self
    where
        T: Into<SuggestionText>,
    {
        Self {
            range,
            text: text.into(),
            tooltip: Some(tooltip),
        }
    }

    /// Constructs a [`Suggestion`] from its range, text (which can either be a
    /// [`String`] or an [`i32`]), and an [`Option`] of [`TextComponent`].
    #[must_use]
    pub fn new<T>(range: StringRange, text: T, tooltip: Option<TextComponent>) -> Self
    where
        T: Into<SuggestionText>,
    {
        Self {
            range,
            text: text.into(),
            tooltip,
        }
    }

    /// Gets the internal [`SuggestionText`] that represents the text of this suggestion,
    /// but as a String cloned from the cache.
    #[must_use]
    pub fn text_as_string(&self) -> String {
        self.text_as_string_ref().clone()
    }

    /// Gets the internal [`SuggestionText`] that represents the text of this suggestion,
    /// but as a reference of a String taken directly from the cache without any cloning.
    #[must_use]
    pub const fn text_as_string_ref(&self) -> &String {
        self.text.cached_text()
    }

    /// Gets the internal [`SuggestionText`] that represents the text of this suggestion,
    /// but as a `&str` taken directly from the cache without any cloning.
    #[must_use]
    pub const fn text_as_str(&self) -> &str {
        self.text.cached_text().as_str()
    }

    /// Applies this [`Suggestion`] into a string,
    /// returning a new [`String`] with the applied suggestion.
    #[must_use]
    pub fn apply(&self, input: &str) -> String {
        let text_string = self.text_as_string_ref();

        if self.range.start == 0 && self.range.end == input.len() {
            return text_string.clone();
        }
        let mut result: String =
            String::with_capacity(input.len() - self.range.len() + text_string.len());
        result.push_str(&input[0..self.range.start]); // usize >= 0
        result.push_str(text_string);
        if self.range.end < input.len() {
            result.push_str(&input[self.range.end..]);
        }
        result
    }

    /// Expands this [`Suggestion`] onto a command with a [`StringRange`],
    /// returning a new [`Suggestion`].
    #[must_use]
    pub fn expand(&self, command: &str, range: StringRange) -> Self {
        if self.range == range {
            return Self::new(self.range, self.text.clone(), self.tooltip.clone());
        }
        let mut result = String::new();
        if range.start < self.range.start {
            result.push_str(&command[range.start..self.range.start]);
        }
        result.push_str(&self.text_as_string());
        if range.end > self.range.end {
            result.push_str(&command[self.range.end..range.end]);
        }
        Self::new(range, result, self.tooltip.clone())
    }
}
