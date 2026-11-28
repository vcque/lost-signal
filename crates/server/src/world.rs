use std::collections::BTreeMap;

use anyhow::{Result, anyhow};
use grid::Grid;
use log::{info, warn};
use losig_core::{
    events::GEvent,
    leaderboard::LeaderboardEntry,
    network::StageInfo,
    sense::{SenseType, Senses, SensesInfo},
    types::{
        ClientAction, Foe, GameOver, GameOverStatus, PlayerId, ServerAction, StageId,
        StageTurn, Tiles, Timeline, TimelineType, Transition,
    },
};

use crate::stage::Stage;

/// Data of a stage that can not change with time or action players
#[derive(Debug, Clone)]
pub struct StageTemplate {
    pub id: String,
    pub name: String,
    pub tiles: Tiles,
    pub orb_spawns: Option<Grid<bool>>,
    pub foes: Vec<Foe>,
    pub fp_regen: u32,
    pub senses: Vec<SenseType>,
    pub timeline_length: u32,
    pub timeline_type: TimelineType,
}

impl StageTemplate {
    pub fn new(
        id: String,
        name: String,
        tiles: Tiles,
        orb_spawns: Option<Grid<bool>>,
        foes: Vec<Foe>,
        fp_regen: u32,
        senses: Vec<SenseType>,
        timeline_length: u32,
        timeline_type: TimelineType,
    ) -> Self {
        Self {
            id,
            name,
            tiles,
            foes,
            orb_spawns,
            fp_regen,
            senses,
            timeline_length,
            timeline_type,
        }
    }
}

impl From<&StageTemplate> for StageInfo {
    fn from(value: &StageTemplate) -> Self {
        StageInfo {
            name: value.name.clone(),
            timeline_length: value.timeline_length,
            timeline_type: value.timeline_type,
            senses: value.senses.clone(),
        }
    }
}

pub enum Limbo {
    Dead(PlayerId),
    MaybeDead(PlayerId),
    Averted(PlayerId, SensesInfo),
    TooFarBehind(PlayerId),
}

/// Info returned by add_command. Game over data might concern other players as they can be saved
/// by another player.
pub struct CommandResult {
    pub limbos: Vec<Limbo>,
    pub timeline_updates: Vec<(StageId, Timeline)>,
    pub outcome: CommandResultOutcome,
}

pub enum CommandResultOutcome {
    Turn {
        stage: StageId,
        stage_turn: StageTurn,
        info: Option<SensesInfo>,
        action: ServerAction,
        events: Vec<GEvent>,
        timeline: Timeline,
    },
    Transition {
        stage_id: StageId,
        stage_info: StageInfo,
        stage_turn: StageTurn,
        info: Option<SensesInfo>,
        timeline: Timeline,
    },
    Gameover(GameOver),
}

pub enum TransitionDestination {
    Stage(StageId),
    End,
}

pub struct Player {
    pub id: PlayerId,
    pub name: String,
    pub stage: Option<StageId>,
    /// Number of turns played over the whole run, across stages
    pub turns: losig_core::types::Turn,
    pub gameover: Option<GameOver>,
}

pub struct World {
    pub player_by_id: BTreeMap<PlayerId, Player>,
    pub stages: Vec<Stage>,
    pub name_gen: usize,
    pub transition_resolver: TransitionResolver,
}

pub type TransitionResolver =
    Box<dyn Fn(&World, usize, Transition) -> TransitionDestination + Send + 'static>;

impl World {
    pub fn new(stages: Vec<StageTemplate>, transition_resolver: TransitionResolver) -> Self {
        World {
            stages: stages.into_iter().map(Stage::new).collect(),
            player_by_id: Default::default(),
            name_gen: 0,
            transition_resolver,
        }
    }

    pub fn new_player(&mut self, pid: PlayerId, name: Option<String>) -> Result<CommandResult> {
        // Retire player if present
        self.retire_player(pid);

        let name = match name {
            // Names are broadcast to other players: bound them like leaderboard names
            Some(name) => name
                .chars()
                .take(LeaderboardEntry::NAME_MAX_CHARS)
                .collect(),
            None => {
                self.name_gen += 1;
                format!("P{}", self.name_gen)
            }
        };
        info!("New player #{pid} created.");
        let new_player = Player {
            id: pid,
            name,
            stage: Some(0),
            turns: 0,
            gameover: None,
        };

        let scr = self.stages[0].add_player(&new_player, Senses::default())?;

        self.player_by_id.insert(pid, new_player);
        self.handle_limbos(&scr.limbos);
        let stage = &self.stages[0];

        Ok(CommandResult {
            limbos: scr.limbos,
            timeline_updates: vec![(0, scr.timeline)],
            outcome: CommandResultOutcome::Transition {
                stage_id: 0,
                stage_info: (&stage.template).into(),
                stage_turn: scr.stage_turn,
                info: scr.senses_info,
                timeline: scr.timeline,
            },
        })
    }

    pub fn retire_player(&mut self, pid: PlayerId) -> Option<GameOver> {
        let player = self.player_by_id.remove(&pid)?;

        if let Some(stage_id) = player.stage {
            self.stages.get_mut(stage_id)?.remove_player(pid)?;
            Some(GameOver::new(player.turns, GameOverStatus::Dead, stage_id))
        } else {
            player.gameover
        }
    }

    pub fn add_command(
        &mut self,
        pid: PlayerId,
        action: ClientAction,
        senses: Senses,
    ) -> Result<CommandResult> {
        let player = self
            .player_by_id
            .get(&pid)
            .ok_or_else(|| anyhow!("No player #{pid} found."))?;
        let stage_id = player
            .stage
            .ok_or_else(|| anyhow!("Trying to transition when not in a stage"))?;
        let stage = self
            .stages
            .get_mut(stage_id)
            .ok_or_else(|| anyhow!("Stage not found"))?;

        let scr = stage.add_command(pid, action, senses.clone())?;
        if let Some(player) = self.player_by_id.get_mut(&pid) {
            player.turns += 1;
        }
        let timeline_updates = vec![(stage_id, scr.timeline)];

        let result = if let Some(transition) = &scr.transition {
            match self.handle_transition(pid, stage_id, *transition, senses) {
                Ok(mut tr_scr) => {
                    tr_scr.limbos.extend(scr.limbos);
                    tr_scr.timeline_updates.extend(timeline_updates);
                    tr_scr
                }
                Err(e) => {
                    return Err(e);
                }
            }
        } else {
            CommandResult {
                limbos: scr.limbos,
                timeline_updates,
                outcome: CommandResultOutcome::Turn {
                    stage: stage_id,
                    stage_turn: scr.stage_turn,
                    info: scr.senses_info,
                    action: scr.action,
                    events: scr.events,
                    timeline: scr.timeline,
                },
            }
        };

        self.handle_limbos(&result.limbos);

        let stage = &mut self.stages[stage_id];
        if stage.players.is_empty() {
            stage.reset();
        }
        Ok(result)
    }

    /// Ends the run of players that a stage removed (dead or too far behind)
    fn handle_limbos(&mut self, limbos: &[Limbo]) {
        for status in limbos {
            let (Limbo::Dead(player_id) | Limbo::TooFarBehind(player_id)) = status else {
                continue;
            };
            let Some(player) = self.player_by_id.get_mut(player_id) else {
                warn!("Could not find player {player_id} for handling limbo");
                continue;
            };
            let Some(stage_id) = player.stage.take() else {
                continue;
            };

            player.gameover = Some(GameOver::new(
                player.turns,
                GameOverStatus::Dead,
                stage_id,
            ));
        }
    }

    fn handle_transition(
        &mut self,
        pid: PlayerId,
        stage_id: StageId,
        transition: Transition,
        senses: Senses,
    ) -> Result<CommandResult> {
        let destination = (self.transition_resolver)(self, stage_id, transition);

        let player = self
            .player_by_id
            .get_mut(&pid)
            .ok_or_else(|| anyhow!("Player not found."))?;

        let stage_id = player
            .stage
            .ok_or_else(|| anyhow!("Trying to transition when not in a stage"))?;
        let stage = self
            .stages
            .get_mut(stage_id)
            .ok_or_else(|| anyhow!("Stage not found"))?;

        stage
            .remove_player(pid)
            .ok_or_else(|| anyhow!("Couldn't find avatar {pid} in stage for transition"))?;

        let limbos_from_leave = stage.handle_limbo();

        match destination {
            TransitionDestination::End => {
                player.stage = None;
                let gameover = GameOver::new(player.turns, GameOverStatus::Win, stage_id);
                player.gameover = Some(gameover.clone());
                Ok(CommandResult {
                    limbos: vec![],
                    timeline_updates: vec![],
                    outcome: CommandResultOutcome::Gameover(gameover),
                })
            }
            TransitionDestination::Stage(stage_id) => {
                player.stage = Some(stage_id);
                let next_stage = &mut self.stages[stage_id];

                let mut scr = next_stage.add_player(player, senses.clone())?;
                scr.limbos.extend(limbos_from_leave);

                Ok(CommandResult {
                    limbos: scr.limbos,
                    timeline_updates: vec![(stage_id, scr.timeline)],
                    outcome: CommandResultOutcome::Transition {
                        stage_id,
                        stage_info: (&next_stage.template).into(),
                        stage_turn: scr.stage_turn,
                        info: scr.senses_info,
                        timeline: scr.timeline,
                    },
                })
            }
        }
    }
    pub fn get_all_infos_for_stage(
        &self,
        stage: StageId,
    ) -> Vec<(PlayerId, StageTurn, SensesInfo)> {
        self.stages
            .get(stage)
            .map(|st| st.get_all_infos())
            .unwrap_or_default()
    }
}
