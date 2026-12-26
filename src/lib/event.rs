    use std::{
        time::{Duration, Instant},
    };

    use anyhow::Result;
    use crossterm::event::{self, Event as CrosstermEvent, KeyEvent, MouseEvent};
    use tokio::sync::mpsc;
    use is_terminal_polyfill::IsTerminal;

    /// Terminal events.
    #[derive(Clone, Copy, Debug)]
    pub enum Event {
        /// Terminal tick.
        Tick,
        /// Key press.
        Key(KeyEvent),
        /// Mouse click/scroll.
        Mouse(MouseEvent),
        /// Terminal resize.
        Resize(u16, u16),
    }

    /// Terminal event handler.
    #[derive(Debug)]
    pub struct EventHandler {
        /// Event receiver channel.
        receiver: mpsc::UnboundedReceiver<Event>,
    }

    impl EventHandler {
        /// Constructs a new instance of [`EventHandler`].
        pub fn new(tick_rate: u64) -> Self {
            let tick_rate = Duration::from_millis(tick_rate);
            let (sender, receiver) = mpsc::unbounded_channel();
            let is_a_tty = std::io::stderr().is_terminal();
            
            tokio::spawn(async move {
                let mut last_tick = Instant::now();
                loop {
                    let timeout = tick_rate
                        .checked_sub(last_tick.elapsed())
                        .unwrap_or(tick_rate);

                    if is_a_tty {
                        // In TTY, poll and read crossterm events
                        match event::poll(timeout) {
                            Ok(true) => match event::read() {
                                Ok(CrosstermEvent::Key(e)) => {
                                    if e.kind == event::KeyEventKind::Press
                                        && sender.send(Event::Key(e)).is_err()
                                    {
                                        break;
                                    }
                                }
                                Ok(CrosstermEvent::Mouse(e)) => {
                                    if sender.send(Event::Mouse(e)).is_err() {
                                        break;
                                    }
                                }
                                Ok(CrosstermEvent::Resize(w, h)) => {
                                    if sender.send(Event::Resize(w, h)).is_err() {
                                        break;
                                    }
                                }
                                Err(_) => break,
                                _ => {}
                            },
                            Ok(false) => {}
                            Err(_) => break,
                        }
                    } else {
                        tokio::time::sleep(timeout).await;
                    }

                    // Send tick event regardless of TTY or other events
                    if last_tick.elapsed() >= tick_rate {
                        if sender.send(Event::Tick).is_err() {
                            break;
                        }
                        last_tick = Instant::now();
                    }
                }
            });

            Self {
                receiver,
            }
        }

        /// Receive the next event from the handler thread.
        pub async fn next(&mut self) -> Result<Event> {
            self.receiver.recv().await.ok_or_else(|| anyhow::anyhow!("event channel closed"))
        }

        /// Non-blocking poll for any already-queued event (used to coalesce key bursts).
        pub fn try_next(&mut self) -> Option<Event> {
            self.receiver.try_recv().ok()
        }
    }
