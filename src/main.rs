use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};

use iced::{
    Color, Element, Length, Task, Theme, Widget,
    alignment::Horizontal,
    clipboard,
    widget::{button, center_x, center_y, column, container, radio, row, text, text_input},
};
use iced_core::text::Wrapping;
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, presets},
    protocol::{AcceptError, ProtocolHandler, Router},
};
use iroh_tickets::{Ticket, endpoint::EndpointTicket};

/// ALPN for our ping protocol.
const PING_ALPN: &[u8] = b"iced-iroh/ping/0";

fn main() -> iced::Result {
    tracing_subscriber::fmt::init();

    iced::application(
        || {
            (
                IcedIrohApp {
                    menu_selected: Some(0),
                    ..Default::default()
                },
                Task::perform(run_receiver(), |res| {
                    ReceiverMessage::ReceiverStarted(res.map_err(|e| e.to_string())).into()
                }),
            )
        },
        IcedIrohApp::update,
        IcedIrohApp::view,
    )
    .run()
}

#[derive(Default)]
struct IcedIrohApp {
    receiver_state: ReceiverState,
    ticket_copied: bool,
    sender_input: String,
    pong_output: String,
    menu_selected: Option<usize>,
    peers: BTreeMap<EndpointId, Peer>,
}

/// A saved peer: its address plus the QUIC connection kept warm so
/// subsequent pings skip connection establishment.
struct Peer {
    addr: EndpointAddr,
    conn: Option<Connection>,
}

#[derive(Default)]
enum ReceiverState {
    #[default]
    Loading,
    // Keep the router alive so the receiver keeps running.
    Ready(Arc<Router>, String),
    Error(String),
}

#[derive(Clone, derive_more::From)]
enum Message {
    Sender(SenderMessage),
    Receiver(ReceiverMessage),
    MenuSelected(usize),
}

#[derive(Clone)]
enum ReceiverMessage {
    ReceiverStarted(Result<Arc<Router>, String>),
    CopyTicket,
    TicketCopied(Result<(), String>),
}

#[derive(Clone)]
enum SenderMessage {
    InputChanged(String),
    PingClicked,
    PingAndSaveClicked,
    PeerPinged(Result<Duration, String>, EndpointId, Option<Connection>),
    PingAndSaved(Result<Duration, String>, EndpointAddr, Option<Connection>),
}

impl IcedIrohApp {
    fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Receiver(message) => self.update_receiver(message),
            Message::Sender(message) => self.update_sender(message),
            Message::MenuSelected(row) => {
                self.menu_selected = Some(row);
                // Clear stale output so results from a previous view don't linger.
                self.pong_output.clear();
                Task::none()
            }
        }
    }

    fn update_receiver(&mut self, message: ReceiverMessage) -> Task<Message> {
        match message {
            ReceiverMessage::ReceiverStarted(res) => self.on_receiver_started(res),
            ReceiverMessage::CopyTicket => self.on_copy_ticket(),
            ReceiverMessage::TicketCopied(res) => self.on_ticket_copied(res),
        }
    }

    fn update_sender(&mut self, message: SenderMessage) -> Task<Message> {
        match message {
            SenderMessage::InputChanged(text) => self.on_input_changed(text),
            SenderMessage::PingClicked => self.on_ping_clicked(),
            SenderMessage::PingAndSaveClicked => self.on_ping_and_save_clicked(),
            SenderMessage::PeerPinged(res, id, conn) => self.on_peer_pinged(res, id, conn),
            SenderMessage::PingAndSaved(res, addr, conn) => self.on_ping_and_saved(res, addr, conn),
        }
    }

    fn on_ping_and_saved(
        &mut self,
        res: Result<Duration, String>,
        addr: EndpointAddr,
        conn: Option<Connection>,
    ) -> Task<Message> {
        match res {
            Err(err) => self.set_pong_output(Err(err)),
            Ok(rtt) => {
                let id = addr.id;
                if self.peers.contains_key(&id) {
                    self.set_pong_output(Err(format!("endpoint {id} is already a peer")));
                } else {
                    self.add_peer(addr, conn);
                    self.set_pong_output(Ok(rtt));
                }
            }
        }
        Task::none()
    }

    fn on_peer_pinged(
        &mut self,
        res: Result<Duration, String>,
        id: EndpointId,
        conn: Option<Connection>,
    ) -> Task<Message> {
        // Store the (possibly re-established) connection back into the peer
        // so the next ping reuses it.
        if let (Ok(_), Some(conn)) = (&res, conn)
            && let Some(peer) = self.peers.get_mut(&id)
        {
            peer.conn = Some(conn);
        }
        self.set_pong_output(res);
        Task::none()
    }

    /// Inserts a peer keyed by its endpoint id. Callers must check for
    /// duplicates via `peers.contains_key` first.
    fn add_peer(&mut self, addr: EndpointAddr, conn: Option<Connection>) {
        self.peers.insert(addr.id, Peer { addr, conn });
    }

    fn set_pong_output(&mut self, res: Result<Duration, String>) {
        self.pong_output = match res {
            Ok(rtt) => format!("ping took: {rtt:?} to complete"),
            Err(err) => format!("err: {err}"),
        };
    }

    /// The shared endpoint handle, available once the receiver is ready.
    fn endpoint(&self) -> Option<Endpoint> {
        match &self.receiver_state {
            ReceiverState::Ready(router, _) => Some(router.endpoint().clone()),
            _ => None,
        }
    }

    fn on_receiver_started(&mut self, res: Result<Arc<Router>, String>) -> Task<Message> {
        self.receiver_state = match res {
            Ok(router) => {
                let ticket = EndpointTicket::new(router.endpoint().addr());
                ReceiverState::Ready(router, ticket.to_string())
            }
            Err(err) => ReceiverState::Error(err),
        };

        Task::none()
    }

    fn on_copy_ticket(&mut self) -> Task<Message> {
        clipboard::write(self.ticket_string()).map(ticket_copied_message)
    }

    fn on_ticket_copied(&mut self, res: Result<(), String>) -> Task<Message> {
        self.ticket_copied = res.is_ok();

        Task::none()
    }

    fn on_input_changed(&mut self, text: String) -> Task<Message> {
        self.sender_input = text;

        Task::none()
    }

    fn on_ping_clicked(&mut self) -> Task<Message> {
        let peer = match self.peer_for_selected_row() {
            Ok(Some(peer)) => peer,
            Ok(None) => return Task::none(),
            Err(err) => {
                self.pong_output = err;
                return Task::none();
            }
        };
        let addr = peer.addr.clone();
        let conn = peer.conn.clone();
        let id = addr.id;
        let Some(ep) = self.endpoint() else {
            return Task::none();
        };
        Task::perform(run_ping(ep, addr, conn), move |(res, conn)| {
            SenderMessage::PeerPinged(res, id, conn).into()
        })
    }

    /// Maps the selected sidebar row to a saved peer.
    /// Rows 0 and 1 are the built-in views; peer rows start at index 2.
    fn peer_for_selected_row(&self) -> Result<Option<&Peer>, String> {
        match self.menu_selected {
            Some(i) if i >= 2 => match self.peers.values().nth(i - 2) {
                Some(peer) => Ok(Some(peer)),
                None => Err(format!(
                    "err: selected peer {i} is out of range ({} peer(s) known)",
                    self.peers.len()
                )),
            },
            _ => Ok(None),
        }
    }

    fn on_ping_and_save_clicked(&mut self) -> Task<Message> {
        let Some(addr) = self.decode_input_addr() else {
            return Task::none();
        };
        let Some(ep) = self.endpoint() else {
            return Task::none();
        };
        Task::perform(run_ping(ep, addr.clone(), None), move |(res, conn)| {
            SenderMessage::PingAndSaved(res, addr, conn).into()
        })
    }

    fn decode_input_addr(&mut self) -> Option<EndpointAddr> {
        match EndpointTicket::decode_string(&self.sender_input) {
            Ok(ticket) => Some(ticket.endpoint_addr().clone()),
            Err(e) => {
                self.pong_output = format!("failed to parse ticket: {e}");
                None
            }
        }
    }

    fn ticket_string(&self) -> String {
        match &self.receiver_state {
            ReceiverState::Ready(_, ticket) => ticket.clone(),
            _ => String::new(),
        }
    }

    fn view(&self) -> impl Widget<Message> {
        let mut sidebar_rows = column![
            radio("This peer", 0, self.menu_selected, Message::MenuSelected).width(Length::Fill),
            radio("Add peer", 1, self.menu_selected, Message::MenuSelected).width(Length::Fill),
        ];
        for (i, (id, _peer)) in self.peers.iter().enumerate() {
            let id = id.to_string();
            let prefix = id.get(..8).unwrap_or(&id);
            let peer_label = format!("Peer {prefix}...");
            sidebar_rows = sidebar_rows.push(
                radio(peer_label, i + 2, self.menu_selected, Message::MenuSelected)
                    .width(Length::Fill)
                    .boxed(),
            );
        }

        let sidebar = container(sidebar_rows.spacing(5).width(Length::Fill))
            .width(200)
            .height(Length::Fill)
            .padding(10)
            .style(|theme: &Theme| {
                let tint = theme.palette().primary.base.color;
                container::Style {
                    background: Some(Color { a: 0.08, ..tint }.into()),
                    ..Default::default()
                }
            });

        let content = container(self.content_view())
            .width(Length::Fill)
            .height(Length::Fill);

        row![sidebar, content]
            .width(Length::Fill)
            .height(Length::Fill)
    }

    fn content_view(&self) -> impl Widget<Message> {
        let body = match self.menu_selected {
            Some(0) | None => self.receiver_view(),
            Some(1) => self.sender_view("Ping and Save", SenderMessage::PingAndSaveClicked.into()),
            Some(_) => self.peer_view(),
        };

        center_y(center_x(body))
    }

    fn peer_view(&self) -> Element<'_, Message> {
        column![
            button("Ping").on_press(SenderMessage::PingClicked.into()),
            text(&self.pong_output)
        ]
        .spacing(10)
        .align_x(Horizontal::Center)
        .boxed()
    }

    fn sender_view(&self, button_label: &'static str, on_press: Message) -> Element<'_, Message> {
        column![
            text_input("Enter ticket", &self.sender_input)
                .on_input(|text| SenderMessage::InputChanged(text).into())
                .multiline(Some(Wrapping::WordOrGlyph))
                .width(480),
            button(button_label).on_press(on_press),
            text(&self.pong_output)
        ]
        .spacing(10)
        .align_x(Horizontal::Center)
        .boxed()
    }

    fn receiver_view(&self) -> Element<'_, Message> {
        match &self.receiver_state {
            ReceiverState::Ready(_, ticket) => self.ready_receiver_view(ticket),
            ReceiverState::Error(err) => text(format!("error: {err}")).boxed(),
            ReceiverState::Loading => text("Starting receiver...").boxed(),
        }
    }

    fn ready_receiver_view<'a>(&'a self, ticket: &'a str) -> Element<'a, Message> {
        column![
            text("My Ticket"),
            text(ticket).width(480).wrapping(Wrapping::WordOrGlyph),
            button(if self.ticket_copied { "Copied" } else { "Copy" })
                .on_press(ReceiverMessage::CopyTicket.into()),
        ]
        .spacing(10)
        .align_x(Horizontal::Center)
        .boxed()
    }
}

fn ticket_copied_message(result: Result<(), clipboard::Error>) -> Message {
    let res = match result {
        Ok(()) => Ok(()),
        Err(e) => Err(format!("{e:?}")),
    };

    ReceiverMessage::TicketCopied(res).into()
}

async fn run_receiver() -> anyhow::Result<Arc<Router>> {
    let endpoint = Endpoint::bind(presets::N0).await?;
    endpoint.online().await;

    let router = Router::builder(endpoint)
        .accept(PING_ALPN, PingProtocol)
        .spawn();

    Ok(Arc::new(router))
}

/// Serves PING/PONG exchanges on every bidirectional stream of a
/// connection, so clients can keep one connection open and ping over
/// fresh streams instead of reconnecting for every ping.
#[derive(Debug, Clone)]
struct PingProtocol;

impl ProtocolHandler for PingProtocol {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        while let Ok(streams) = connection.accept_bi().await {
            self.serve_stream(streams).await?;
        }
        // The peer closed the connection.
        Ok(())
    }
}

impl PingProtocol {
    /// Serves a single PING/PONG exchange on one bidirectional stream.
    async fn serve_stream(
        &self,
        (mut send, mut recv): (iroh::endpoint::SendStream, iroh::endpoint::RecvStream),
    ) -> Result<(), AcceptError> {
        let req = recv.read_to_end(4).await.map_err(AcceptError::from_err)?;
        if req != b"PING" {
            return Ok(());
        }
        send.write_all(b"PONG")
            .await
            .map_err(AcceptError::from_err)?;
        send.finish()?;
        Ok(())
    }
}

/// Pings `addr`, reusing the stored connection when it is still alive and
/// (re)connecting otherwise. Returns the measured RTT together with the
/// connection to keep warm in the peers map.
async fn run_ping(
    ep: Endpoint,
    addr: EndpointAddr,
    conn: Option<Connection>,
) -> (Result<Duration, String>, Option<Connection>) {
    // Reuse the stored connection while it is still alive.
    if let Some(conn) = conn.filter(|c| c.close_reason().is_none())
        && let Ok(rtt) = ping_over(&conn).await
    {
        return (Ok(rtt), Some(conn));
    }
    // Otherwise (re)connect and keep the new connection warm.
    match ep.connect(addr, PING_ALPN).await {
        Ok(conn) => ping_conn(conn).await,
        Err(err) => (Err(err.to_string()), None),
    }
}

/// Pings over a freshly established connection and returns the RTT together
/// with the connection to keep warm.
async fn ping_conn(conn: Connection) -> (Result<Duration, String>, Option<Connection>) {
    match ping_over(&conn).await {
        Ok(rtt) => (Ok(rtt), Some(conn)),
        Err(err) => (Err(err.to_string()), None),
    }
}

/// Sends PING on a fresh bidirectional stream of an existing connection
/// and measures the round trip until PONG arrives.
async fn ping_over(conn: &Connection) -> anyhow::Result<Duration> {
    let (mut send, mut recv) = conn.open_bi().await?;
    let start = Instant::now();
    send.write_all(b"PING").await?;
    send.finish()?;
    let response = recv.read_to_end(4).await?;
    anyhow::ensure!(
        response == b"PONG",
        "unexpected ping response: {response:?}"
    );
    Ok(start.elapsed())
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{EndpointAddr, SecretKey};

    #[test]
    fn input_changed_updates_sender_input() {
        let mut app = IcedIrohApp::default();

        let _ = app.update(SenderMessage::InputChanged("ticket".into()).into());

        assert_eq!(app.sender_input, "ticket");
    }

    #[test]
    fn peer_pinged_ok_formats_rtt() {
        let mut app = IcedIrohApp::default();
        let id = test_addr(1).id;

        let _ =
            app.update(SenderMessage::PeerPinged(Ok(Duration::from_millis(42)), id, None).into());

        assert_eq!(app.pong_output, "ping took: 42ms to complete");
    }

    #[test]
    fn peer_pinged_err_formats_error() {
        let mut app = IcedIrohApp::default();
        let id = test_addr(1).id;

        let _ = app.update(SenderMessage::PeerPinged(Err("boom".into()), id, None).into());

        assert_eq!(app.pong_output, "err: boom");
    }

    #[test]
    fn ping_and_save_clicked_with_invalid_ticket_reports_error() {
        let mut app = IcedIrohApp::default();
        let _ = app.update(SenderMessage::InputChanged("not-a-ticket".into()).into());

        let _ = app.update(SenderMessage::PingAndSaveClicked.into());

        assert!(app.pong_output.contains("failed to parse ticket"));
    }

    #[test]
    fn ping_clicked_with_out_of_range_peer_index_reports_error() {
        let mut app = IcedIrohApp::default();
        let _ = app.update(Message::MenuSelected(5));

        let _ = app.update(SenderMessage::PingClicked.into());

        assert!(app.pong_output.contains("out of range"));
    }

    #[test]
    fn ticket_copied_toggles_flag() {
        let mut app = IcedIrohApp::default();

        let _ = app.update(ReceiverMessage::TicketCopied(Ok(())).into());
        assert!(app.ticket_copied);

        let _ = app.update(ReceiverMessage::TicketCopied(Err("nope".into())).into());
        assert!(!app.ticket_copied);
    }

    #[test]
    fn receiver_started_error_sets_error_state() {
        let mut app = IcedIrohApp::default();

        let _ = app.update(ReceiverMessage::ReceiverStarted(Err("fail".into())).into());

        assert!(matches!(&app.receiver_state, ReceiverState::Error(err) if err == "fail"));
    }

    #[test]
    fn ticket_string_is_empty_unless_ready() {
        let app = IcedIrohApp::default();

        assert_eq!(app.ticket_string(), "");
    }

    #[test]
    fn copy_ticket_without_ready_state_copies_empty_string() {
        let mut app = IcedIrohApp::default();

        let _ = app.update(ReceiverMessage::CopyTicket.into());

        assert_eq!(app.ticket_string(), "");
    }

    #[test]
    fn ticket_copied_message_maps_result() {
        assert!(matches!(
            ticket_copied_message(Ok(())),
            Message::Receiver(ReceiverMessage::TicketCopied(Ok(())))
        ));
        assert!(matches!(
            ticket_copied_message(Err(clipboard::Error::ClipboardUnavailable)),
            Message::Receiver(ReceiverMessage::TicketCopied(Err(_)))
        ));
    }

    #[test]
    fn sidebar_row_selected_clears_pong_output() {
        let mut app = IcedIrohApp::default();
        let id = test_addr(1).id;
        let _ =
            app.update(SenderMessage::PeerPinged(Ok(Duration::from_millis(42)), id, None).into());
        assert!(!app.pong_output.is_empty());

        let _ = app.update(Message::MenuSelected(1));

        assert_eq!(app.menu_selected, Some(1));
        assert_eq!(app.pong_output, "");
    }

    #[test]
    fn view_builds_in_loading_and_error_states() {
        let app = IcedIrohApp::default();
        let _ = app.view();

        let app = IcedIrohApp {
            receiver_state: ReceiverState::Error("x".into()),
            ..Default::default()
        };
        let _ = app.view();
    }

    fn test_addr(byte: u8) -> EndpointAddr {
        let secret = SecretKey::from_bytes(&[byte; 32]);
        EndpointAddr::new(secret.public())
    }

    #[test]
    fn ping_and_saved_saves_new_peer_and_reports_rtt() {
        let mut app = IcedIrohApp::default();
        let addr = test_addr(1);

        let _ = app.update(
            SenderMessage::PingAndSaved(Ok(Duration::from_millis(7)), addr.clone(), None).into(),
        );

        assert_eq!(app.peers.len(), 1);
        assert_eq!(app.peers.get(&addr.id).map(|p| &p.addr), Some(&addr));
        assert_eq!(app.pong_output, "ping took: 7ms to complete");
    }

    #[test]
    fn ping_and_saved_saves_distinct_peers() {
        let mut app = IcedIrohApp::default();

        let _ = app.update(
            SenderMessage::PingAndSaved(Ok(Duration::from_millis(1)), test_addr(1), None).into(),
        );
        let _ = app.update(
            SenderMessage::PingAndSaved(Ok(Duration::from_millis(2)), test_addr(2), None).into(),
        );

        assert_eq!(app.peers.len(), 2);
    }

    #[test]
    fn ping_and_saved_with_already_saved_id_is_deduped() {
        let mut app = IcedIrohApp::default();
        let addr = test_addr(1);
        let _ = app.update(
            SenderMessage::PingAndSaved(Ok(Duration::from_millis(7)), addr.clone(), None).into(),
        );
        assert_eq!(app.peers.len(), 1);

        let _ = app.update(
            SenderMessage::PingAndSaved(Ok(Duration::from_millis(9)), addr.clone(), None).into(),
        );

        let id = addr.id;
        assert_eq!(app.peers.len(), 1, "duplicate peer must not be saved");
        assert_eq!(
            app.pong_output,
            format!("err: endpoint {id} is already a peer")
        );
    }

    #[test]
    fn ping_and_saved_with_error_does_not_save_peer() {
        let mut app = IcedIrohApp::default();

        let _ =
            app.update(SenderMessage::PingAndSaved(Err("boom".into()), test_addr(1), None).into());

        assert!(app.peers.is_empty());
        assert_eq!(app.pong_output, "err: boom");
    }

    #[test]
    fn sidebar_peer_row_selected_sets_menu_and_clears_pong_output() {
        let mut app = IcedIrohApp::default();
        let _ = app.update(
            SenderMessage::PingAndSaved(Ok(Duration::from_millis(7)), test_addr(1), None).into(),
        );
        assert!(!app.pong_output.is_empty());

        let _ = app.update(Message::MenuSelected(2));

        assert_eq!(app.menu_selected, Some(2));
        assert_eq!(app.pong_output, "");
    }

    #[test]
    fn peer_row_resolves_to_saved_peer() {
        let mut app = IcedIrohApp::default();
        let addr = test_addr(1);
        app.add_peer(addr.clone(), None);
        let _ = app.update(Message::MenuSelected(2));

        assert_eq!(
            app.peer_for_selected_row().unwrap().map(|p| &p.addr),
            Some(&addr)
        );
    }

    #[test]
    fn peer_for_selected_row_returns_none_for_builtin_rows() {
        let mut app = IcedIrohApp::default();
        app.add_peer(test_addr(1), None);

        for row in [0, 1] {
            let _ = app.update(Message::MenuSelected(row));
            assert!(matches!(app.peer_for_selected_row(), Ok(None)));
        }

        app.menu_selected = None;
        assert!(matches!(app.peer_for_selected_row(), Ok(None)));
    }

    #[test]
    fn peer_for_selected_row_errors_when_peer_index_out_of_range() {
        let mut app = IcedIrohApp::default();
        app.add_peer(test_addr(1), None);

        let _ = app.update(Message::MenuSelected(3));

        match app.peer_for_selected_row() {
            Err(err) => {
                assert!(err.contains("out of range"));
                assert!(err.contains("1 peer(s) known"));
            }
            Ok(_) => panic!("row 3 has no saved peer"),
        }
    }

    #[tokio::test]
    async fn ping_roundtrip_over_loopback_reuses_warm_connection() {
        let server = Endpoint::bind(presets::N0).await.unwrap();
        let router = Router::builder(server.clone())
            .accept(PING_ALPN, PingProtocol)
            .spawn();
        // Direct addresses are available as soon as the endpoint is bound,
        // so no relay round-trip is needed for a local ping.
        let addr = server.addr();

        let client = Endpoint::bind(presets::N0).await.unwrap();
        let (res, conn) = run_ping(client.clone(), addr.clone(), None).await;
        assert!(res.is_ok(), "initial ping failed: {res:?}");
        let conn = conn.expect("successful ping keeps the connection warm");

        // The second ping reuses the stored connection.
        let (res, conn) = run_ping(client, addr, Some(conn)).await;
        assert!(res.is_ok(), "warm ping failed: {res:?}");
        assert!(conn.is_some());

        router.shutdown().await.unwrap();
    }

    #[test]
    fn ping_clicked_with_valid_peer_row_does_not_report_lookup_error() {
        let mut app = IcedIrohApp::default();
        let _ = app.update(
            SenderMessage::PingAndSaved(Ok(Duration::from_millis(7)), test_addr(1), None).into(),
        );
        let _ = app.update(Message::MenuSelected(2));

        let _ = app.update(SenderMessage::PingClicked.into());

        assert_eq!(app.pong_output, "");
    }
}
