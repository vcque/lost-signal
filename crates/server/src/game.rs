use anyhow::Result;
use log::warn;
use losig_core::{
    network::{CommandMessage, ServerMessage, TransitionMessage, TurnMessage},
    types::PlayerId,
};

use crate::{
    services::Services,
    world::{CommandResult, CommandResultOutcome, Limbo},
    ws_server::{Recipient, ServerMessageWithRecipient},
};

/// More like GameAPI
pub struct Game {
    services: Services,
}

impl Game {
    pub fn new(services: Services) -> Self {
        Game { services }
    }

    pub fn new_player(&mut self, pid: PlayerId, name: Option<String>) -> Result<()> {
        let result = {
            let mut world = self.services.world.lock().unwrap();
            world.new_player(pid, name)?
        };
        // Use turn 1 for new player messages
        self.handle_command_result(pid, 1, result)
    }

    pub fn player_command(
        &mut self,
        CommandMessage {
            player_id,
            turn,
            action,
            senses,
        }: CommandMessage,
    ) -> Result<()> {
        let result = {
            let mut world = self.services.world.lock().unwrap();
            world.add_command(player_id, action, senses)?
        };
        self.handle_command_result(player_id, turn, result)
    }

    fn handle_command_result(
        &mut self,
        player_id: PlayerId,
        turn: u64,
        CommandResult {
            timeline_updates,
            limbos,
            outcome,
        }: CommandResult,
    ) -> Result<()> {
        match outcome {
            CommandResultOutcome::Turn {
                stage,
                stage_turn,
                info,
                action,
                events,
                timeline,
            } => {
                // Send turn result with senses info
                let msg = TurnMessage {
                    player_id,
                    turn,
                    stage_turn,
                    stage,
                    action,
                    info,
                    events,
                    timeline,
                };
                let msg = ServerMessageWithRecipient {
                    recipient: Recipient::Single(player_id),
                    message: ServerMessage::Turn(msg),
                };
                self.services.sender.send(msg).unwrap();
            }
            CommandResultOutcome::Transition {
                stage_id,
                stage_info,
                stage_turn,
                info,
                timeline,
            } => {
                let msg = TransitionMessage {
                    player_id,
                    turn,
                    stage_id,
                    stage_info,
                    stage_turn,
                    info,
                    timeline,
                };
                let msg = ServerMessageWithRecipient {
                    recipient: Recipient::Single(player_id),
                    message: ServerMessage::Transition(msg),
                };
                self.services.sender.send(msg).unwrap();
            }
            CommandResultOutcome::Gameover(gameover) => {
                let msg = ServerMessageWithRecipient {
                    recipient: Recipient::Single(player_id),
                    message: ServerMessage::GameOver(gameover),
                };
                self.services.sender.send(msg).unwrap();
            }
        }
        for (stage_id, timeline) in timeline_updates {
            let infos = {
                let world = self.services.world.lock().unwrap();
                world.get_all_infos_for_stage(stage_id)
            };
            for (pid, stage_turn, senses_info) in infos {
                if pid == player_id {
                    // Don't send timeline update to player
                    continue;
                }
                let msg = ServerMessageWithRecipient {
                    recipient: Recipient::Single(pid),
                    message: ServerMessage::Timeline(
                        stage_id,
                        stage_turn,
                        timeline,
                        Some(senses_info),
                    ),
                };
                self.services.sender.send(msg).unwrap();
            }
        }

        for limbo in limbos {
            match limbo {
                Limbo::Dead(player_id) | Limbo::TooFarBehind(player_id) => {
                    // The world already computed the game over when ending the run
                    let gameover = {
                        let world = self.services.world.lock().unwrap();
                        world
                            .player_by_id
                            .get(&player_id)
                            .and_then(|player| player.gameover.clone())
                    };
                    let Some(gameover) = gameover else {
                        warn!("No game over recorded for player {player_id}");
                        continue;
                    };
                    let msg = ServerMessageWithRecipient {
                        recipient: Recipient::Single(player_id),
                        message: ServerMessage::GameOver(gameover),
                    };
                    self.services.sender.send(msg).unwrap();
                }
                Limbo::Averted(pid, senses_info) => {
                    let msg = ServerMessageWithRecipient {
                        recipient: Recipient::Single(pid),
                        message: ServerMessage::Limbo {
                            averted: true,
                            senses_info: Some(*senses_info),
                        },
                    };
                    self.services.sender.send(msg).unwrap();
                }
                Limbo::MaybeDead(pid) => {
                    let msg = ServerMessageWithRecipient {
                        recipient: Recipient::Single(pid),
                        message: ServerMessage::Limbo {
                            averted: false,
                            senses_info: None,
                        },
                    };
                    self.services.sender.send(msg).unwrap();
                }
            }
        }

        Ok(())
    }
}
