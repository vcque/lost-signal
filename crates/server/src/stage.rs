use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, anyhow};
use log::warn;
use losig_core::{
    events::{GEvent, GameEvent, Target},
    fov,
    sense::{Senses, SensesInfo},
    types::{
        Avatar, AvatarId, ClientAction, FOCUS_MAX, Foe, HP_MAX, MAX_WITHOUT_PLAY, Offset, Orb,
        PlayerId, Position, ServerAction, StageTurn, TURN_FOR_HP_REGEN, Tile, Timeline,
        TimelineType, Transition, Turn,
    },
};

use crate::{
    action,
    events::{EventSenses, EventSource, GameEventSource, gather_events},
    foes,
    sense::gather,
    sense_bounds::SenseBounds,
    world::{Limbo, Player, StageTemplate},
};

/// Stage that can handle async actions from players
pub struct Stage {
    /*
     * Static stage info
     */
    pub template: StageTemplate,
    seed: u64,

    /*
     * Rollback handling
     */
    pub head_turn: Turn,
    pub players: BTreeMap<PlayerId, StagePlayer>,
    states: BTreeMap<Turn, StageState>,
    pub diffs: Vec<TurnDiff>,
    pub bounds: SenseBounds,
}

impl Stage {
    pub fn new(stage: StageTemplate) -> Self {
        let head_turn: Turn = 0;
        let avatars = Default::default();
        let seed: u64 = rand::random();

        let mut new = Self {
            template: stage,
            seed,
            head_turn,
            players: Default::default(),
            states: Default::default(),
            diffs: vec![TurnDiff::default()],
            bounds: Default::default(),
        };

        let state = StageState {
            turn: head_turn,
            foes: new.template.foes.clone(),
            orb: orb_spawn(&new, head_turn),
            avatars,
            player: None,
            events: EventManager::default(),
        };
        new.states.insert(head_turn, state);
        new
    }

    #[cfg(feature = "tui")]
    pub fn head_state(&self) -> &StageState {
        self.states.last_key_value().unwrap().1
    }

    pub fn tail_state(&self) -> &StageState {
        self.states.first_key_value().unwrap().1
    }

    pub fn state_for(&self, aid: PlayerId) -> Option<StageState> {
        let tracker = self.players.get(&aid)?;
        Some(self.states.get(&tracker.turn)?.clone())
    }

    pub fn add_player(&mut self, player: &Player, senses: Senses) -> Result<StageCommandResult> {
        self.players
            .insert(player.id, StagePlayer::new(player, self.head_turn));

        self.player_turn(player.id, ServerAction::Enter, senses)
    }

    pub fn remove_player(&mut self, pid: PlayerId) -> Option<()> {
        self.players.remove(&pid)?;
        self.bounds.release(pid);
        self.clean_history();
        Some(())
    }

    pub fn add_command(
        &mut self,
        pid: PlayerId,
        action: ClientAction,
        senses: Senses,
    ) -> Result<StageCommandResult> {
        let action = action::convert_client(action, self, pid);
        self.player_turn(pid, action, senses)
    }

    pub fn player_turn(
        &mut self,
        pid: PlayerId,
        action: ServerAction,
        mut senses: Senses,
    ) -> Result<StageCommandResult> {
        let mut player = self
            .players
            .get(&pid)
            .ok_or_else(|| anyhow!("Could not find player"))?
            .clone();

        // Remove state if this is the sole player on it, otherwise clone
        let players_on_turn = self
            .players
            .values()
            .filter(|p| p.turn == player.turn)
            .count();

        let mut state = if players_on_turn == 1 {
            self.states.remove(&player.turn).unwrap()
        } else {
            self.states[&player.turn].clone()
        };

        // Senses filtering
        senses.restrict_to(&self.template.senses);

        // Focus handling
        player.focus = (player.focus + self.template.fp_regen as u8).min(FOCUS_MAX);
        let focus_cost = senses.cost();
        let has_focus = focus_cost <= player.focus;
        if has_focus {
            player.focus -= focus_cost;
        } else {
            senses = Senses::default();
        }

        // Diff handling
        player.turn += 1;
        let stage_turn = player.turn;
        let avatar_diff = AvatarCmd {
            action,
            senses: senses.clone(),
            leaves: false,
        };

        // Add turns to head if player is at the head
        if player.turn > self.head_turn {
            for _ in 0..player.turn - self.head_turn {
                self.diffs.push(TurnDiff::default());
            }
            self.head_turn = player.turn;
        }

        let diff_index = self.diff_index(player.turn);
        self.diffs[diff_index]
            .cmd_by_avatar
            .push((pid, avatar_diff));
        match self.template.timeline_type {
            TimelineType::Immediate => {
                let previous_diff = self.diffs[diff_index - 1].clone();
                for (other_id, mut cmd) in previous_diff.cmd_by_avatar {
                    cmd.action = ServerAction::Wait;
                    cmd.leaves = false;
                    self.diffs[diff_index].cmd_by_avatar.push((other_id, cmd));
                }

                for player in self.players.values_mut() {
                    if player.id == pid {
                        continue;
                    }
                    player.turn = stage_turn;
                }
            }
            TimelineType::Asynchronous => {}
        };
        let turn_diff = &self.diffs[diff_index];

        // Update state based on diff
        state.player = Some(player);
        self.enact_turn(&mut state, turn_diff);
        let mut player = state.player.take().unwrap();
        let transition = player.transition.take();
        let avatar;
        if transition.is_some() {
            self.diffs[diff_index]
                .cmd_by_avatar
                .iter_mut()
                .find_map(|(aid, cmd)| if *aid == pid { Some(cmd) } else { None })
                .unwrap()
                .leaves = true;
            avatar = state.avatars.remove(&pid).unwrap();
        } else {
            avatar = state.avatars[&pid].clone();
        }

        // Insert state back
        self.states.insert(player.turn, state);

        // Save player
        self.players.insert(pid, player);

        // Gather info, update bounds
        let (info, events) = if has_focus && transition.is_none() {
            let info = gather(&senses, self, pid);

            let state = &self.states[&stage_turn];
            let events = gather_events(&senses, self, state, pid);
            self.bind_states(stage_turn, &avatar, &info);
            (Some(info), events)
        } else {
            (None, vec![])
        };

        // Rollback
        self.rollback_from(stage_turn);

        // Limbo
        let limbos = self.handle_limbo();

        // Clean
        self.clean_history();

        Ok(StageCommandResult {
            stage_turn,
            limbos,
            events,
            senses_info: info,
            action,
            transition,
            timeline: self.timeline(),
        })
    }

    /// Recomputes the states from the given turn and forward
    fn rollback_from(&mut self, turn: StageTurn) -> Option<()> {
        let mut state = self.states[&turn].clone();

        let mut turns_to_save = self
            .players
            .values()
            .map(|tr| tr.turn)
            .collect::<BTreeSet<_>>();

        turns_to_save.insert(self.head_turn);

        for turn in (turn + 1)..(self.head_turn + 1) {
            let index = self.diff_index(turn);
            let diff = &self.diffs[index];
            self.enact_turn(&mut state, diff);
            if turns_to_save.contains(&turn) {
                self.states.insert(turn, state.clone());
            }
        }

        Some(())
    }

    pub fn diff_index(&self, turn: StageTurn) -> usize {
        let turn_diff = self.head_turn - turn;
        self.diffs.len() - 1 - turn_diff as usize
    }

    /// Remove old states that are no more used: e.g. turns older than the earliest avatar turn
    fn clean_history(&mut self) {
        if let Some(oldest_turn) = self.players.values().map(|tr| tr.turn).min() {
            let index = self.diff_index(oldest_turn);
            self.diffs.drain(0..index);
            let tail = self.tail_turn();
            self.states.retain(|key, _| *key >= tail);
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.template.clone());
    }

    fn gather_info(&self, pid: PlayerId, senses: &Senses) -> Result<SensesInfo> {
        Ok(gather(senses, self, pid))
    }

    /// Update a state based on the diff
    fn enact_turn(&self, state: &mut StageState, diff: &TurnDiff) {
        state.turn += 1;
        for avatar in state.avatars.values_mut() {
            avatar.turns_not_played += 1;
        }
        state.events.clear();
        // Turn init
        if let Some(ref mut orb) = state.orb
            && orb.excited
        {
            state.orb = orb_spawn(self, state.turn);
        }

        self.enact_avatars(state, diff);
        self.enact_foes(state, &self.bounds);
        self.welcome_avatar(state, diff);

        self.bounds.enforce(state);

        // Phase out avatars behind in time
        let mut to_phase_out: Vec<AvatarId> = vec![];
        for avatar in state.avatars.values() {
            if avatar.turns_not_played > MAX_WITHOUT_PLAY {
                state.events.add(GameEventSource {
                    senses: EventSenses::All,
                    source: EventSource::Position(avatar.position),
                    event: GameEvent::AvatarFadedOut(Target::Avatar(avatar.player_id)),
                });
                to_phase_out.push(avatar.id);
            }
        }

        for aid in to_phase_out {
            state.avatars.remove(&aid);
        }
    }

    /// Apply the turn of each avatar
    fn enact_avatars(&self, state: &mut StageState, diff: &TurnDiff) {
        for (
            aid,
            AvatarCmd {
                action: player_action,
                senses,
                leaves: transitions,
            },
        ) in diff.cmd_by_avatar.iter()
        {
            let Some(avatar) = state.avatars.get(aid) else {
                continue;
            };

            if avatar.is_dead() {
                continue;
            }

            let mut avatar = avatar.clone();
            avatar.turns_not_played = 0;

            // Regen
            if state.turn.is_multiple_of(TURN_FOR_HP_REGEN) {
                avatar.hp = (avatar.hp + 1).min(HP_MAX);
            }

            // Execute the action
            action::act(player_action, &mut avatar, state, self);

            // Player on stairs
            if matches!(
                self.template.tiles.get(avatar.position),
                Tile::StairUp | Tile::StairDown
            ) && let Some(ref mut player) = state.player
                && avatar.player_id == player.id
            {
                player.transition = Some(Transition::Stairs(avatar.position));
            }

            // Orb on tile
            if let Some(ref mut orb) = state.orb {
                if avatar.position == orb.position {
                    orb.excited = true;
                    if let Some(ref mut player) = state.player
                        && avatar.player_id == player.id
                    {
                        player.transition = Some(Transition::Orb);
                    }
                }

                // Orb in sight
                if fov::can_see(
                    &self.template.tiles,
                    avatar.position,
                    orb.position,
                    senses.sight.get(),
                ) & !orb.excited
                {
                    orb.excited = true;
                    state.events.add(GameEventSource {
                        senses: EventSenses::All,
                        source: EventSource::Position(orb.position),
                        event: GameEvent::OrbSeen,
                    });
                }
            }

            if let Some(ref mut player) = state.player {
                // If pylon is adjacent, recharges focus
                for x in -1..2 {
                    for y in -1..2 {
                        let offset = Offset { x, y };
                        let position = avatar.position + offset;
                        let tile = self.template.tiles.get(position);
                        if matches!(tile, Tile::Pylon) {
                            player.focus = FOCUS_MAX;
                        }
                    }
                }
            }

            avatar.turns += 1;

            if *transitions {
                state.avatars.remove(aid);
            } else {
                state.avatars.insert(*aid, avatar);
            }
        }
    }

    /// Apply the turn of each foe
    fn enact_foes(&self, state: &mut StageState, bindings: &SenseBounds) {
        // Foes are static for now
        for i in 0..state.foes.len() {
            let foe = state.foes[i].clone();
            let mutator = foes::act(&foe, self, state, bindings);
            mutator(&mut state.foes[i]);
        }
    }

    fn welcome_avatar(&self, state: &mut StageState, diff: &TurnDiff) {
        for (pid, cmd) in diff.cmd_by_avatar.iter() {
            let pid = *pid;
            if cmd.action == ServerAction::Enter {
                let spawn_position = self.find_spawns();
                let position = spawn_position[pid as usize % spawn_position.len()];

                let mut avatar = Avatar::new(pid);
                avatar.position = position;
                state.avatars.insert(pid, avatar);
            }
        }
    }

    pub fn find_spawns(&self) -> Vec<Position> {
        self.template
            .tiles
            .grid
            .indexed_iter()
            .filter_map(|((x, y), t)| {
                if *t == Tile::Spawn {
                    Some(Position { x, y })
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn handle_limbo(&mut self) -> Vec<Limbo> {
        let statuses = self.limbo_check();
        for status in statuses.iter() {
            match status {
                Limbo::Dead(pid) | Limbo::TooFarBehind(pid) => {
                    self.players.remove(pid);
                }
                &Limbo::MaybeDead(aid) => {
                    self.players.get_mut(&aid).unwrap().limbo = true;
                }
                &Limbo::Averted(aid, _) => {
                    self.players.get_mut(&aid).unwrap().limbo = false;
                }
            }
        }

        statuses
    }

    /// Returns deaths, maybedeaths and reverted deaths
    fn limbo_check(&mut self) -> Vec<Limbo> {
        // Sort avatars by turn (earliest to latest)
        let mut aid_n_trackers: Vec<_> = self.players.iter().map(|(a, b)| (*a, b)).collect();
        aid_n_trackers.sort_by_key(|(_, tr)| tr.turn);

        let mut has_earlier_alive = false;
        let mut results = vec![];

        for (aid, tracker) in aid_n_trackers {
            let Some(state) = self.states.get(&tracker.turn) else {
                warn!("Tracker of {aid} has no state!");
                continue;
            };

            let Some(avatar) = state.avatars.get(&aid).cloned() else {
                warn!("State of {aid} tracker has no corresponding avatar!");
                continue;
            };

            if tracker.turn.abs_diff(self.head_turn) > self.template.timeline_length as u64 {
                results.push(Limbo::TooFarBehind(avatar.player_id));
                continue;
            }

            let in_limbo = tracker.limbo;
            let dead = avatar.is_dead();
            let status = match (has_earlier_alive, in_limbo, avatar.is_dead()) {
                (false, _, true) => Some(Limbo::Dead(avatar.player_id)),
                (_, true, false) => {
                    // Get senses from the diff at this turn
                    let index = self.diff_index(tracker.turn);
                    let senses = self
                        .diffs
                        .get(index)
                        .and_then(|diff| diff.get_avatar_diff(aid))
                        .map(|avatar_diff| &avatar_diff.senses)
                        .cloned()
                        .unwrap_or_default();

                    let senses_info = self.gather_info(aid, &senses).unwrap_or_default();
                    Some(Limbo::Averted(aid, senses_info))
                }
                (true, false, true) => Some(Limbo::MaybeDead(aid)),
                _ => None, // If state does not change, do not notify
            };

            if !dead {
                has_earlier_alive = true;
            }

            if let Some(status) = status {
                results.push(status);
            }
        }
        results
    }

    fn timeline(&self) -> Timeline {
        Timeline {
            head: self.head_turn,
            tail: self.tail_turn(),
        }
    }

    pub fn tail_turn(&self) -> StageTurn {
        self.head_turn + 1 - self.diffs.len() as StageTurn
    }

    fn bind_states(&mut self, turn: StageTurn, avatar: &Avatar, info: &SensesInfo) {
        if self.diffs.is_empty() {
            return;
        }
        if let Some(selfi) = &info.selfi {
            self.bounds.add_self_bounds(
                avatar.player_id,
                turn,
                avatar.player_id as AvatarId,
                selfi,
            );
        };

        if let Some(sight) = &info.sight {
            self.bounds.add_sight_bounds(avatar, turn, sight);
        }
    }

    pub fn get_all_infos(&self) -> Vec<(PlayerId, StageTurn, SensesInfo)> {
        let mut results = vec![];

        for (&pid, tracker) in &self.players {
            let index = self.diff_index(tracker.turn);
            let senses = self
                .diffs
                .get(index)
                .and_then(|diff| diff.get_avatar_diff(pid))
                .map(|avatar_diff| &avatar_diff.senses)
                .cloned()
                .unwrap_or_default();

            let info = self.gather_info(pid, &senses).unwrap_or_default();
            results.push((pid, tracker.turn, info));
        }

        results
    }
}

/// State of the player in this stage
#[derive(Clone)]
pub struct StagePlayer {
    pub id: PlayerId,
    pub turn: StageTurn,
    /// Needed to have access to the player name in info gathering
    pub player_name: String,
    pub focus: u8,
    pub transition: Option<Transition>,
    /// Limbo means a message of MaybeDead has been sent to the player and is awaiting
    /// cancelation/confirmation
    limbo: bool,
}

impl StagePlayer {
    fn new(player: &Player, turn: Turn) -> Self {
        Self {
            id: player.id,
            player_name: player.name.clone(),
            turn,
            limbo: false,
            focus: FOCUS_MAX,
            transition: None,
        }
    }
}

/// State of a stage for a given turn.
#[derive(Clone)]
pub struct StageState {
    pub turn: StageTurn,
    pub foes: Vec<Foe>,
    pub orb: Option<Orb>,
    pub avatars: BTreeMap<PlayerId, Avatar>,

    /// The player that is currently playing. only set on the current's player turn. Empty for
    /// rollbacks.
    pub player: Option<StagePlayer>,

    pub events: EventManager,
}

impl StageState {
    pub fn find_foe(&self, position: Position) -> Option<(usize, &Foe)> {
        self.foes
            .iter()
            .enumerate()
            .filter(|f| f.1.alive())
            .find(|(_, f)| f.position == position)
    }
}

#[derive(Clone, Default)]
pub struct EventManager {
    inner: Vec<GameEventSource>,
}

impl EventManager {
    pub fn add(&mut self, event: GameEventSource) {
        self.inner.push(event);
    }

    pub fn clear(&mut self) {
        self.inner.clear();
    }

    pub fn get(&self) -> &[GameEventSource] {
        &self.inner
    }
}

/// What's needed to recompute a stage state
#[derive(Clone, Default)]
pub struct TurnDiff {
    pub cmd_by_avatar: Vec<(AvatarId, AvatarCmd)>,
}

impl TurnDiff {
    pub fn get_avatar_diff(&self, avatar_id: AvatarId) -> Option<&AvatarCmd> {
        self.cmd_by_avatar
            .iter()
            .find(|(aid, _)| *aid == avatar_id)
            .map(|(_, cmd)| cmd)
    }
}

#[derive(Clone, Debug)]
pub struct AvatarCmd {
    pub action: ServerAction,
    pub senses: Senses,
    pub leaves: bool,
}

pub struct StageCommandResult {
    pub stage_turn: StageTurn,
    pub limbos: Vec<Limbo>,
    pub senses_info: Option<SensesInfo>,
    pub action: ServerAction,
    pub events: Vec<GEvent>,
    pub transition: Option<Transition>,
    pub timeline: Timeline,
}

fn orb_spawn(stage: &Stage, stage_turn: StageTurn) -> Option<Orb> {
    let orb_spawns = stage.template.orb_spawns.as_ref()?;

    let spawns: Vec<Position> = orb_spawns
        .indexed_iter()
        .filter(|(_, val)| **val)
        .map(|(pos, _)| Position::from(pos))
        .collect();

    if spawns.is_empty() {
        warn!("Couldn't find a spawn point for lvl");
        return None;
    }

    // Deterministic random selection based on seed and stage_turn
    // Using a simple hash combination
    let hash = stage
        .seed
        .wrapping_add(stage_turn)
        .wrapping_mul(6364136223846793005);
    let i = (hash as usize) % spawns.len();

    Some(Orb {
        position: spawns[i],
        excited: false,
    })
}
