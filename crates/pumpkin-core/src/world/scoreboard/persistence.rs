//! Minecraft 26.3 ScoreboardSaveData.Packed and its nested codecs.
use super::{
    CollisionRule, FxHashMap, NameTagVisibility, NamedColor, NumberFormat, RenderType, Scoreboard,
    ScoreboardDisplaySlot, ScoreboardObjective, ScoreboardScore, Team, TextComponent, VarInt,
};
use pumpkin_nbt::{compound::NbtCompound, tag::NbtTag};
use pumpkin_util::version::JavaMinecraftVersion;
use pumpkin_world::world_info::{WorldInfoError, data_files};
use std::path::Path;

/// Vanilla fields not represented by Pumpkin's live objectives and teams yet.
#[derive(Clone, Debug, Default)]
pub(super) struct RetainedFields {
    pub objectives: FxHashMap<String, NbtCompound>,
    pub teams: FxHashMap<String, NbtCompound>,
}

pub(super) const SLOTS: [(ScoreboardDisplaySlot, &str); 19] = [
    (ScoreboardDisplaySlot::List, "list"),
    (ScoreboardDisplaySlot::Sidebar, "sidebar"),
    (ScoreboardDisplaySlot::BelowName, "below_name"),
    (ScoreboardDisplaySlot::TeamBlack, "sidebar.team.black"),
    (
        ScoreboardDisplaySlot::TeamDarkBlue,
        "sidebar.team.dark_blue",
    ),
    (
        ScoreboardDisplaySlot::TeamDarkGreen,
        "sidebar.team.dark_green",
    ),
    (
        ScoreboardDisplaySlot::TeamDarkAqua,
        "sidebar.team.dark_aqua",
    ),
    (ScoreboardDisplaySlot::TeamDarkRed, "sidebar.team.dark_red"),
    (
        ScoreboardDisplaySlot::TeamDarkPurple,
        "sidebar.team.dark_purple",
    ),
    (ScoreboardDisplaySlot::TeamGold, "sidebar.team.gold"),
    (ScoreboardDisplaySlot::TeamGray, "sidebar.team.gray"),
    (
        ScoreboardDisplaySlot::TeamDarkGray,
        "sidebar.team.dark_gray",
    ),
    (ScoreboardDisplaySlot::TeamBlue, "sidebar.team.blue"),
    (ScoreboardDisplaySlot::TeamGreen, "sidebar.team.green"),
    (ScoreboardDisplaySlot::TeamAqua, "sidebar.team.aqua"),
    (ScoreboardDisplaySlot::TeamRed, "sidebar.team.red"),
    (
        ScoreboardDisplaySlot::TeamLightPurple,
        "sidebar.team.light_purple",
    ),
    (ScoreboardDisplaySlot::TeamYellow, "sidebar.team.yellow"),
    (ScoreboardDisplaySlot::TeamWhite, "sidebar.team.white"),
];

fn invalid(field: &str) -> WorldInfoError {
    WorldInfoError::DeserializationError(format!("Invalid scoreboard.dat field {field}"))
}

fn rows<'a>(data: &'a NbtCompound, name: &str) -> Result<Vec<&'a NbtCompound>, WorldInfoError> {
    match data.get(name) {
        None => Ok(Vec::new()),
        Some(NbtTag::List(rows)) => rows
            .iter()
            .map(|tag| match tag {
                NbtTag::Compound(row) => Ok(row),
                _ => Err(invalid(name)),
            })
            .collect(),
        _ => Err(invalid(name)),
    }
}

fn required<'a>(row: &'a NbtCompound, name: &str) -> Result<&'a str, WorldInfoError> {
    row.get_string(name).ok_or_else(|| invalid(name))
}

fn text_tag(text: &TextComponent) -> NbtTag {
    text.to_nbt_tag_for_version(&JavaMinecraftVersion::V_26_3)
}

fn read_format(row: &NbtCompound) -> Result<Option<NumberFormat>, WorldInfoError> {
    let Some(tag) = row.get("format") else {
        return Ok(None);
    };
    let NbtTag::Compound(data) = tag else {
        return Err(invalid("format"));
    };
    let kind = required(data, "type")?;
    Ok(Some(
        match kind.strip_prefix("minecraft:").unwrap_or(kind) {
            "blank" => NumberFormat::Blank,
            "fixed" => NumberFormat::Fixed(TextComponent::from_nbt(
                data.get("value").ok_or_else(|| invalid("format.value"))?,
            )),
            "styled" => {
                let mut component = data.clone();
                component.child_tags.remove("type");
                component.put_string("text", String::new());
                NumberFormat::Styled(
                    *TextComponent::from_nbt(&NbtTag::Compound(component))
                        .0
                        .style,
                )
            }
            _ => return Err(invalid("format.type")),
        },
    ))
}

fn write_format(format: &NumberFormat) -> NbtTag {
    let mut data = NbtCompound::new();
    match format {
        NumberFormat::Blank => data.put_string("type", "minecraft:blank".to_string()),
        NumberFormat::Fixed(value) => {
            data.put_string("type", "minecraft:fixed".to_string());
            data.put("value", text_tag(value));
        }
        NumberFormat::Styled(style) => {
            let mut text = TextComponent::empty();
            text.0.style.as_mut().clone_from(style);
            data = text.to_nbt_compound_for_version(&JavaMinecraftVersion::V_26_3);
            data.child_tags.remove("text");
            data.put_string("type", "minecraft:styled".to_string());
        }
    }
    NbtTag::Compound(data)
}

fn read_text(row: &NbtCompound, name: &str, default: &str) -> TextComponent {
    row.get(name).map_or_else(
        || TextComponent::text(default.to_owned()),
        TextComponent::from_nbt,
    )
}

fn copy_extra(row: &NbtCompound, fields: &[&str]) -> NbtCompound {
    let mut extra = NbtCompound::new();
    for field in fields {
        if let Some(tag) = row.get(field) {
            extra.put(field, tag.clone());
        }
    }
    extra
}

impl Scoreboard {
    pub fn load_saved(folder: &Path) -> Result<Self, WorldInfoError> {
        data_files::read_scoreboard(folder)?
            .map_or_else(|| Ok(Self::default()), |data| Self::decode(&data))
    }

    pub fn save(&self, folder: &Path) -> Result<(), WorldInfoError> {
        data_files::write_scoreboard(folder, self.encode())
    }

    fn decode(data: &NbtCompound) -> Result<Self, WorldInfoError> {
        let mut board = Self::default();
        for row in rows(data, "Objectives")? {
            let name = required(row, "Name")?;
            let render_type = match row.get_string("RenderType").unwrap_or("integer") {
                "integer" => RenderType::Integer,
                "hearts" => RenderType::Hearts,
                _ => return Err(invalid("RenderType")),
            };
            let objective = ScoreboardObjective::new(
                name,
                read_text(row, "DisplayName", name),
                render_type,
                read_format(row)?,
                required(row, "CriteriaName")?,
            );
            if board
                .objectives
                .insert(name.to_owned(), objective)
                .is_some()
            {
                return Err(invalid("duplicate objective"));
            }
            board
                .retained_fields
                .objectives
                .insert(name.to_owned(), copy_extra(row, &["display_auto_update"]));
        }
        for row in rows(data, "PlayerScores")? {
            let name = required(row, "Name")?;
            let objective = required(row, "Objective")?;
            if !board.objectives.contains_key(objective) {
                return Err(invalid("PlayerScores.Objective"));
            }
            let mut score = ScoreboardScore::new(
                name,
                objective,
                VarInt(row.get_int("Score").unwrap_or_default()),
                row.get("display").map(TextComponent::from_nbt),
                read_format(row)?,
            );
            score.locked = row.get_bool("Locked").unwrap_or(false);
            if board
                .scores
                .entry(objective.to_owned())
                .or_default()
                .insert(name.to_owned(), score)
                .is_some()
            {
                return Err(invalid("duplicate score"));
            }
        }
        if let Some(slots) = data.get("DisplaySlots") {
            let NbtTag::Compound(slots) = slots else {
                return Err(invalid("DisplaySlots"));
            };
            for (slot, key) in SLOTS {
                if let Some(name) = slots.get_string(key) {
                    if !board.objectives.contains_key(name) {
                        return Err(invalid("DisplaySlots objective"));
                    }
                    board.display_slots.insert(slot, name.to_owned());
                }
            }
        }
        board.decode_teams(data)?;
        Ok(board)
    }

    fn decode_teams(&mut self, data: &NbtCompound) -> Result<(), WorldInfoError> {
        for row in rows(data, "Teams")? {
            let name = required(row, "Name")?;
            let visibility = match row.get_string("NameTagVisibility").unwrap_or("always") {
                "always" => NameTagVisibility::Always,
                "never" => NameTagVisibility::Never,
                "hideForOtherTeams" => NameTagVisibility::HideForOtherTeams,
                "hideForOwnTeam" => NameTagVisibility::HideForOwnTeam,
                _ => return Err(invalid("NameTagVisibility")),
            };
            let collision = match row.get_string("CollisionRule").unwrap_or("always") {
                "always" => CollisionRule::Always,
                "never" => CollisionRule::Never,
                "pushOtherTeams" => CollisionRule::PushOtherTeams,
                "pushOwnTeam" => CollisionRule::PushOwnTeam,
                _ => return Err(invalid("CollisionRule")),
            };
            let mut players = Vec::new();
            if let Some(tag) = row.get("Players") {
                let NbtTag::List(members) = tag else {
                    return Err(invalid("Players"));
                };
                for member in members {
                    let NbtTag::String(member) = member else {
                        return Err(invalid("Players member"));
                    };
                    players.push(member.to_string());
                }
            }
            let team = Team {
                name: name.to_owned(),
                display_name: read_text(row, "DisplayName", name),
                options: (i8::from(row.get_bool("AllowFriendlyFire").unwrap_or(true))
                    * Team::ALLOW_FRIENDLY_FIRE)
                    | (i8::from(row.get_bool("SeeFriendlyInvisibles").unwrap_or(true))
                        * Team::SEE_FRIENDLY_INVISIBLES),
                nametag_visibility: visibility,
                collision_rule: collision,
                color: NamedColor::try_from(row.get_string("TeamColor").unwrap_or("white"))
                    .unwrap_or(NamedColor::White),
                player_prefix: read_text(row, "MemberNamePrefix", ""),
                player_suffix: read_text(row, "MemberNameSuffix", ""),
                players,
            };
            if self.teams.insert(name.to_owned(), team).is_some() {
                return Err(invalid("duplicate team"));
            }
            self.sync_has_teams();
            self.retained_fields.teams.insert(
                name.to_owned(),
                copy_extra(row, &["DeathMessageVisibility", "TeamColor"]),
            );
        }
        Ok(())
    }

    fn encode(&self) -> NbtCompound {
        let mut data = NbtCompound::new();
        let mut objectives: Vec<_> = self.objectives.values().collect();
        objectives.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        data.put_list(
            "Objectives",
            objectives
                .into_iter()
                .map(|objective| {
                    let mut row = self
                        .retained_fields
                        .objectives
                        .get(&objective.name)
                        .cloned()
                        .unwrap_or_default();
                    row.put_string("Name", objective.name.clone());
                    row.put_string("CriteriaName", objective.criterion.clone());
                    row.put("DisplayName", text_tag(&objective.display_name));
                    row.put_string(
                        "RenderType",
                        match objective.render_type {
                            RenderType::Integer => "integer",
                            RenderType::Hearts => "hearts",
                        }
                        .to_owned(),
                    );
                    if let Some(format) = &objective.number_format {
                        row.put("format", write_format(format));
                    }
                    NbtTag::Compound(row)
                })
                .collect(),
        );
        let mut scores: Vec<_> = self
            .scores
            .values()
            .flat_map(|rows| rows.values())
            .collect();
        scores.sort_unstable_by(|a, b| {
            (&a.objective_name, &a.entity_name).cmp(&(&b.objective_name, &b.entity_name))
        });
        data.put_list(
            "PlayerScores",
            scores
                .into_iter()
                .map(|score| {
                    let mut row = NbtCompound::new();
                    row.put_string("Name", score.entity_name.clone());
                    row.put_string("Objective", score.objective_name.clone());
                    row.put_int("Score", score.value.0);
                    row.put_bool("Locked", score.locked);
                    if let Some(display) = &score.display_name {
                        row.put("display", text_tag(display));
                    }
                    if let Some(format) = &score.number_format {
                        row.put("format", write_format(format));
                    }
                    NbtTag::Compound(row)
                })
                .collect(),
        );
        let mut slots = NbtCompound::new();
        for (slot, key) in SLOTS {
            if let Some(name) = self.display_slots.get(&slot) {
                slots.put_string(key, name.clone());
            }
        }
        data.put_compound("DisplaySlots", slots);
        data.put_list("Teams", self.encode_teams());
        data
    }

    fn encode_teams(&self) -> Vec<NbtTag> {
        let mut teams: Vec<_> = self.teams.values().collect();
        teams.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        teams
            .into_iter()
            .map(|team| {
                let mut row = self
                    .retained_fields
                    .teams
                    .get(&team.name)
                    .cloned()
                    .unwrap_or_default();
                row.put_string("Name", team.name.clone());
                row.put("DisplayName", text_tag(&team.display_name));
                // "reset" is vanilla's uncolored team; Pumpkin represents it as white.
                if team.color != NamedColor::White || row.get_string("TeamColor") != Some("reset") {
                    row.put_string("TeamColor", team.color.name().to_owned());
                }
                row.put_bool("AllowFriendlyFire", team.is_allow_friendly_fire());
                row.put_bool("SeeFriendlyInvisibles", team.can_see_friendly_invisibles());
                row.put_string(
                    "NameTagVisibility",
                    team.nametag_visibility.to_str().to_owned(),
                );
                row.put_string("CollisionRule", team.collision_rule.to_str().to_owned());
                row.put("MemberNamePrefix", text_tag(&team.player_prefix));
                row.put("MemberNameSuffix", text_tag(&team.player_suffix));
                row.put_list(
                    "Players",
                    team.players
                        .iter()
                        .map(|name| NbtTag::String(name.as_str().into()))
                        .collect(),
                );
                NbtTag::Compound(row)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::NoTarget;
    use super::*;

    #[test]
    fn offline_rows_empty_objectives_and_metadata_survive_roundtrip() {
        let mut board = Scoreboard::new();
        for name in ["empty", "deaths"] {
            board.add_objective(
                &NoTarget,
                ScoreboardObjective::new(
                    name,
                    TextComponent::text(name),
                    RenderType::Integer,
                    Some(NumberFormat::Blank),
                    "dummy",
                ),
            );
        }
        let mut score = ScoreboardScore::new(
            "offline",
            "deaths",
            VarInt(-3),
            Some(TextComponent::text("Offline player")),
            Some(NumberFormat::Fixed(TextComponent::text("three"))),
        );
        score.locked = false;
        board.update_score(&NoTarget, score);
        board.set_display_objective(&NoTarget, ScoreboardDisplaySlot::TeamRed, Some("deaths"));
        let decoded = Scoreboard::decode(&board.encode()).unwrap();
        assert_eq!(decoded.objectives, board.objectives);
        assert_eq!(decoded.scores, board.scores);
        assert_eq!(decoded.display_slots, board.display_slots);
        assert!(decoded.get_objective("empty").is_some());
        assert!(decoded.get_objective("missing").is_none());
    }

    #[test]
    fn malformed_data_is_not_treated_as_empty() {
        let mut data = NbtCompound::new();
        data.put_int("Objectives", 42);
        assert!(Scoreboard::decode(&data).is_err());
    }
}
