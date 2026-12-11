use pumpkin_data::entity::MobCategory;

/// How a mob treats players by default.
///
/// Classification only, not the vanilla `Enemy` check
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Temperament {
    Passive,
    Neutral,
    Hostile,
}

impl Temperament {
    /// A grudge outranks the category: the neutral monsters are `MONSTER` too.
    #[must_use]
    pub fn classify(is_neutral: bool, category: &MobCategory) -> Self {
        if is_neutral {
            Self::Neutral
        } else if category == &MobCategory::MONSTER {
            Self::Hostile
        } else {
            Self::Passive
        }
    }
}
