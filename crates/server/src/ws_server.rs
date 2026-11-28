//! WebSocket front of the server.
//!
//! Runs a tokio runtime on its own thread, with one task per connection and a router task that
//! delivers server messages to connections. The game itself stays synchronous: it receives
//! client messages through a std channel and sends its answers through `ServerMessageSender`.

use std::{collections::HashMap, net::SocketAddr, sync::mpsc, thread::spawn, time::Duration};

use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use log::{debug, error, info, warn};
use losig_core::{
    network::{ClientMessage, ServerMessage},
    types::PlayerId,
};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc::{
        Receiver, Sender, UnboundedReceiver, UnboundedSender, channel, error::TrySendError,
        unbounded_channel,
    },
    time::{interval, sleep, timeout},
};
use tokio_tungstenite::{
    accept_async,
    tungstenite::{Bytes, Message},
};

const ADDR: &str = "127.0.0.1:9001";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// A connection that sends nothing (not even a pong) for this long is considered dead
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// Messages waiting to be written to a connection. A client that lets it fill up is dropped.
const OUTGOING_QUEUE: usize = 256;

pub enum Recipient {
    Broadcast,
    Single(PlayerId),
    #[allow(unused)]
    Multi(Vec<PlayerId>),
}

/// Server message with recipient
pub struct ServerMessageWithRecipient {
    pub recipient: Recipient,
    pub message: ServerMessage,
}

/// Used by the game to send messages to players
pub type ServerMessageSender = UnboundedSender<ServerMessageWithRecipient>;

type ConnId = u64;

/// Connection lifecycle, reported by connection tasks to the router
enum ConnEvent {
    Connected(ConnId, Sender<Message>),
    /// The connection sent a message for this player
    Identified(ConnId, PlayerId),
    Disconnected(ConnId),
}

pub struct WsServer {
    cm_tx: mpsc::Sender<ClientMessage>,
    sm_rx: UnboundedReceiver<ServerMessageWithRecipient>,
}

impl WsServer {
    pub fn new() -> (WsServer, ServerMessageSender, mpsc::Receiver<ClientMessage>) {
        let (cm_tx, cm_rx) = mpsc::channel();
        let (sm_tx, sm_rx) = unbounded_channel();
        (WsServer { cm_tx, sm_rx }, sm_tx, cm_rx)
    }

    pub fn run(self) {
        spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    error!("Could not start the network runtime: {e}");
                    return;
                }
            };

            if let Err(e) = runtime.block_on(self.serve()) {
                error!("Network server stopped: {e}");
            }
        });
    }

    async fn serve(self) -> Result<()> {
        let Self { cm_tx, sm_rx } = self;

        let listener = TcpListener::bind(ADDR).await?;
        info!("Launching server on {ADDR}");

        let (ev_tx, ev_rx) = unbounded_channel();
        tokio::spawn(route(sm_rx, ev_rx));

        let mut next_id: ConnId = 0;
        loop {
            let (stream, addr) = match listener.accept().await {
                Ok(connection) => connection,
                Err(e) => {
                    // e.g. out of file descriptors: back off instead of spinning
                    warn!("Could not accept connection: {e}");
                    sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            next_id += 1;
            tokio::spawn(handle_connection(
                next_id,
                stream,
                addr,
                cm_tx.clone(),
                ev_tx.clone(),
            ));
        }
    }
}

/// Delivers server messages to the connections of their recipients
async fn route(
    mut sm_rx: UnboundedReceiver<ServerMessageWithRecipient>,
    mut ev_rx: UnboundedReceiver<ConnEvent>,
) {
    let mut conns: HashMap<ConnId, Sender<Message>> = HashMap::new();
    let mut conn_by_player: HashMap<PlayerId, ConnId> = HashMap::new();

    loop {
        tokio::select! {
            // Connection events first: a player is identified before the game even sees their
            // message, so this guarantees the answer finds their connection.
            biased;

            Some(event) = ev_rx.recv() => match event {
                ConnEvent::Connected(id, tx) => {
                    conns.insert(id, tx);
                }
                ConnEvent::Identified(id, pid) => {
                    conn_by_player.insert(pid, id);
                }
                ConnEvent::Disconnected(id) => {
                    conns.remove(&id);
                    conn_by_player.retain(|_, conn| *conn != id);
                }
            },

            message = sm_rx.recv() => {
                let Some(ServerMessageWithRecipient { recipient, message }) = message else {
                    // The game dropped its sender: nothing left to deliver
                    break;
                };
                let frame = match encode(&message) {
                    Ok(frame) => frame,
                    Err(e) => {
                        error!("Could not encode server message: {e}");
                        continue;
                    }
                };

                let ids: Vec<ConnId> = match recipient {
                    Recipient::Broadcast => conns.keys().copied().collect(),
                    Recipient::Single(pid) => conn_by_player.get(&pid).copied().into_iter().collect(),
                    Recipient::Multi(pids) => pids
                        .iter()
                        .filter_map(|pid| conn_by_player.get(pid).copied())
                        .collect(),
                };

                for id in ids {
                    let Some(tx) = conns.get(&id) else { continue };
                    match tx.try_send(frame.clone()) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            warn!("Connection #{id} is not keeping up, dropping it");
                            // Dropping the sender ends the connection's writer
                            conns.remove(&id);
                            conn_by_player.retain(|_, conn| *conn != id);
                        }
                        Err(TrySendError::Closed(_)) => {
                            // Already closing, its Disconnected event will clean up
                        }
                    }
                }
            }
        }
    }
}

async fn handle_connection(
    id: ConnId,
    stream: TcpStream,
    addr: SocketAddr,
    cm_tx: mpsc::Sender<ClientMessage>,
    ev_tx: UnboundedSender<ConnEvent>,
) {
    let ws = match timeout(HANDSHAKE_TIMEOUT, accept_async(stream)).await {
        Ok(Ok(ws)) => ws,
        Ok(Err(e)) => {
            warn!("Handshake with {addr} failed: {e}");
            return;
        }
        Err(_) => {
            warn!("Handshake with {addr} timed out");
            return;
        }
    };
    info!("Incoming connection from {addr}");

    let (mut sink, mut stream) = ws.split();
    let (tx, rx) = channel::<Message>(OUTGOING_QUEUE);
    let _ = ev_tx.send(ConnEvent::Connected(id, tx));

    let writer = write_loop(&mut sink, rx);

    let reader = async {
        let mut player: Option<PlayerId> = None;
        loop {
            let frame = match timeout(IDLE_TIMEOUT, stream.next()).await {
                Err(_) => {
                    info!("Connection from {addr} timed out");
                    break;
                }
                Ok(None) => break,
                Ok(Some(Err(e))) => {
                    debug!("Couldn't read from {addr}: {e}");
                    break;
                }
                Ok(Some(Ok(frame))) => frame,
            };

            let message = match frame {
                Message::Close(_) => break,
                Message::Text(text) => decode(&text),
                Message::Binary(_) => {
                    warn!("Binary frame from {addr} ignored: the protocol is JSON text");
                    continue;
                }
                // Pings are answered by tungstenite, pongs only keep the connection alive
                _ => continue,
            };
            let message = match message {
                Ok(message) => message,
                Err(e) => {
                    warn!("Invalid message from {addr}: {e}");
                    continue;
                }
            };

            if let Some(pid) = message.player_id
                && player != Some(pid)
            {
                player = Some(pid);
                let _ = ev_tx.send(ConnEvent::Identified(id, pid));
            }

            if cm_tx.send(message).is_err() {
                // The game is gone
                break;
            }
        }
    };

    tokio::select! {
        _ = writer => {}
        _ = reader => {}
    }

    let _ = ev_tx.send(ConnEvent::Disconnected(id));
    let _ = sink.close().await;
    info!("Connection from {addr} closed");
}

/// Writes queued messages, and pings the client so dead connections get noticed
async fn write_loop<S>(sink: &mut S, mut rx: Receiver<Message>)
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let mut ping = interval(PING_INTERVAL);
    // The first tick is immediate
    ping.tick().await;

    loop {
        let message = tokio::select! {
            message = rx.recv() => match message {
                Some(message) => message,
                // The router dropped this connection
                None => break,
            },
            _ = ping.tick() => Message::Ping(Bytes::new()),
        };

        if let Err(e) = sink.send(message).await {
            debug!("Couldn't write: {e}");
            break;
        }
    }
}

/// The protocol is JSON over text frames, so that any client can speak it
fn decode(text: &str) -> Result<ClientMessage> {
    Ok(serde_json::from_str(text)?)
}

fn encode(message: &ServerMessage) -> Result<Message> {
    Ok(Message::text(serde_json::to_string(message)?))
}
