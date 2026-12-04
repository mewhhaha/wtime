#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use wtime_wasi_host::{OsReactor, ReactorEvent, ReactorInterest, ReactorToken};

fn connected_nonblocking_tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback listener");
    let addr = listener.local_addr().expect("listener local_addr");
    let client = TcpStream::connect(addr).expect("connect loopback client");
    let (server, _) = listener.accept().expect("accept loopback server");
    client
        .set_nonblocking(true)
        .expect("set client nonblocking");
    server
        .set_nonblocking(true)
        .expect("set server nonblocking");
    (client, server)
}

#[test]
fn waker_before_poll_does_not_miss_wakeup() {
    let reactor = OsReactor::new().expect("create reactor");
    let waker = reactor.waker();

    // Multiple wakeups before `poll` must coalesce without blocking or overflowing.
    for _ in 0..64 {
        waker.wake().expect("coalesced wake");
    }

    let mut events = Vec::new();
    let start = Instant::now();
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(5)))
        .expect("poll after pre-wake");
    let elapsed = start.elapsed();

    assert_eq!(n, 0, "wakeup-only poll must return 0 non-waker events");
    assert!(events.is_empty());
    assert!(
        elapsed < Duration::from_millis(50),
        "pre-wake poll took too long: {elapsed:?}"
    );

    // Wakeup must have been drained; an immediate zero-timeout poll returns 0 cleanly.
    let n2 = reactor
        .poll(&mut events, Some(Duration::ZERO))
        .expect("poll after drain");
    assert_eq!(n2, 0);
    assert!(events.is_empty());
}

#[test]
fn waker_interrupts_blocked_poll_across_threads() {
    let reactor = OsReactor::new().expect("create reactor");
    let waker = reactor.waker();
    let wake_sent_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let wake_sent_clone = Arc::clone(&wake_sent_at);

    let handle = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        *wake_sent_clone.lock().unwrap() = Some(Instant::now());
        waker.wake().expect("cross-thread wake");
    });

    let mut events = Vec::new();
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(5)))
        .expect("poll interrupted by waker");
    let wake_latency = wake_sent_at
        .lock()
        .unwrap()
        .expect("waker thread should have stamped send time")
        .elapsed();

    handle.join().expect("join waker thread");
    assert_eq!(n, 0);
    assert!(events.is_empty());
    assert!(
        wake_latency < Duration::from_millis(50),
        "cross-thread wake latency exceeded 50ms: {wake_latency:?}"
    );

    // Also verify infinite-timeout (`None`) poll wakes cleanly across threads.
    let waker2 = reactor.waker();
    let wake_sent_at2: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    let wake_sent_clone2 = Arc::clone(&wake_sent_at2);
    let handle2 = thread::spawn(move || {
        thread::sleep(Duration::from_millis(15));
        *wake_sent_clone2.lock().unwrap() = Some(Instant::now());
        waker2.wake().expect("cross-thread wake on infinite poll");
    });

    let n_inf = reactor
        .poll(&mut events, None)
        .expect("infinite poll interrupted by waker");
    let wake_latency2 = wake_sent_at2
        .lock()
        .unwrap()
        .expect("second waker timestamp")
        .elapsed();
    handle2.join().expect("join second waker thread");

    assert_eq!(n_inf, 0);
    assert!(events.is_empty());
    assert!(
        wake_latency2 < Duration::from_millis(50),
        "infinite-poll wake latency exceeded 50ms: {wake_latency2:?}"
    );
}

#[test]
fn waker_after_reactor_drop_is_safe() {
    let reactor = OsReactor::new().expect("create reactor");
    let waker1 = reactor.waker();
    let waker2 = waker1.clone();
    drop(reactor);

    // Allocate fresh sockets immediately after reactor drop to stress FD/handle recycling.
    let (mut client, mut server) = connected_nonblocking_tcp_pair();

    // Waking dropped reactor from multiple threads must be a safe no-op and never touch recycled
    // descriptors.
    let barrier = Arc::new(Barrier::new(2));
    let b2 = Arc::clone(&barrier);
    let t = thread::spawn(move || {
        b2.wait();
        for _ in 0..32 {
            waker2.wake().expect("wake after drop on worker thread");
        }
    });
    barrier.wait();
    for _ in 0..32 {
        waker1.wake().expect("wake after drop on main thread");
    }
    t.join().expect("join worker");

    // Verify freshly opened sockets remain completely unaffected.
    client.write_all(b"intact").expect("write to fresh socket");
    let mut buf = [0u8; 6];
    let mut read_total = 0;
    let deadline = Instant::now() + Duration::from_secs(2);
    while read_total < buf.len() && Instant::now() < deadline {
        match server.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("unexpected read error: {e}"),
        }
    }
    assert_eq!(&buf[..read_total], b"intact");
}

#[test]
fn reserved_waker_token_rejected_with_invalid_input() {
    let reactor = OsReactor::new().expect("create reactor");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");
    let (client, _server) = connected_nonblocking_tcp_pair();
    let udp = UdpSocket::bind("127.0.0.1:0").expect("bind udp");
    udp.set_nonblocking(true).expect("set udp nonblocking");

    let reserved = ReactorToken(u64::MAX);

    assert_eq!(
        reactor
            .register_tcp_listener(&listener, reserved, ReactorInterest::READABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        reactor
            .reregister_tcp_listener(&listener, reserved, ReactorInterest::READABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        reactor
            .register_tcp_stream(&client, reserved, ReactorInterest::READABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        reactor
            .reregister_tcp_stream(&client, reserved, ReactorInterest::WRITABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        reactor
            .register_udp_socket(&udp, reserved, ReactorInterest::READABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        reactor
            .reregister_udp_socket(&udp, reserved, ReactorInterest::WRITABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        reactor.deregister_token(reserved).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    // `ReactorToken::MAX_USER` (`u64::MAX - 1`) must be accepted.
    reactor
        .register_udp_socket(&udp, ReactorToken::MAX_USER, ReactorInterest::WRITABLE)
        .expect("MAX_USER token must be allowed");
    reactor
        .deregister_udp_socket(&udp)
        .expect("deregister MAX_USER socket");
}

#[test]
fn tcp_listener_accept_stream_read_write_and_hangup() {
    let reactor = OsReactor::new().expect("create reactor");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let addr = listener.local_addr().expect("listener addr");
    listener
        .set_nonblocking(true)
        .expect("set listener nonblocking");

    let listener_tok = ReactorToken(1);
    let server_tok = ReactorToken(2);
    let client_tok = ReactorToken(3);

    reactor
        .register_tcp_listener(&listener, listener_tok, ReactorInterest::READABLE)
        .expect("register listener");

    let mut events = Vec::new();
    assert_eq!(
        reactor
            .poll(&mut events, Some(Duration::ZERO))
            .expect("initial listener poll"),
        0
    );

    // Connect a client; listener should become readable for accept.
    let mut client = TcpStream::connect(addr).expect("connect client");
    client
        .set_nonblocking(true)
        .expect("set client nonblocking");

    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll for accept");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, listener_tok);
    assert!(events[0].readable);

    let (mut server, _) = listener.accept().expect("accept client");
    server
        .set_nonblocking(true)
        .expect("set server nonblocking");
    reactor
        .deregister_tcp_listener(&listener)
        .expect("deregister listener");

    reactor
        .register_tcp_stream(&server, server_tok, ReactorInterest::READABLE)
        .expect("register server stream");
    reactor
        .register_tcp_stream(&client, client_tok, ReactorInterest::WRITABLE)
        .expect("register client stream");

    // Client stream should report writable readiness immediately.
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll client writable");
    assert!(n >= 1);
    let client_ev = events
        .iter()
        .find(|e| e.token == client_tok)
        .expect("client writable event");
    assert!(client_ev.writable);

    reactor
        .deregister_tcp_stream(&client)
        .expect("deregister client stream");

    // Send data from client -> server should report readable.
    client.write_all(b"hello-os-reactor").expect("client write");

    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll server readable");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, server_tok);
    assert!(events[0].readable);
    assert!(!events[0].hangup);

    let mut buf = [0u8; 64];
    let got = server.read(&mut buf).expect("server read");
    assert_eq!(&buf[..got], b"hello-os-reactor");

    // Peer shuts down write side and drops -> server should observe hangup / EOF.
    client
        .shutdown(Shutdown::Write)
        .expect("shutdown client write half");
    drop(client);

    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll server hangup");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, server_tok);
    assert!(
        events[0].hangup || events[0].readable,
        "expected hangup or EOF readable event, got {:?}",
        events[0]
    );
    #[cfg(target_os = "linux")]
    assert!(
        events[0].hangup,
        "Linux epoll with EPOLLRDHUP must set hangup on peer shutdown: {:?}",
        events[0]
    );

    let eof = server.read(&mut buf).expect("server read EOF");
    assert_eq!(eof, 0);

    reactor
        .deregister_tcp_stream(&server)
        .expect("deregister server stream");
}

#[test]
fn udp_socket_readable_and_writable() {
    let reactor = OsReactor::new().expect("create reactor");
    let rx = UdpSocket::bind("127.0.0.1:0").expect("bind udp rx");
    let tx = UdpSocket::bind("127.0.0.1:0").expect("bind udp tx");
    rx.set_nonblocking(true).expect("set rx nonblocking");
    tx.set_nonblocking(true).expect("set tx nonblocking");
    let rx_addr = rx.local_addr().expect("rx local_addr");

    let rx_tok = ReactorToken(100);
    let tx_tok = ReactorToken(101);

    reactor
        .register_udp_socket(&rx, rx_tok, ReactorInterest::READABLE)
        .expect("register udp rx");
    reactor
        .register_udp_socket(&tx, tx_tok, ReactorInterest::WRITABLE)
        .expect("register udp tx");

    let mut events = Vec::new();
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll udp writable");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, tx_tok);
    assert!(events[0].writable);
    assert!(!events[0].readable);

    reactor
        .deregister_udp_socket(&tx)
        .expect("deregister udp tx");

    tx.send_to(b"udp-payload-42", rx_addr)
        .expect("send udp datagram");

    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll udp readable");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, rx_tok);
    assert!(events[0].readable);
    assert!(!events[0].error);

    let mut buf = [0u8; 64];
    let (len, _) = rx.recv_from(&mut buf).expect("recv udp datagram");
    assert_eq!(&buf[..len], b"udp-payload-42");

    reactor
        .deregister_udp_socket(&rx)
        .expect("deregister udp rx");
}

#[test]
fn reregister_switches_interests_and_deregister_stops_events() {
    let reactor = OsReactor::new().expect("create reactor");
    let (a, mut b) = connected_nonblocking_tcp_pair();

    // Register with READABLE only: nothing written by peer yet, so no events.
    reactor
        .register_tcp_stream(&a, ReactorToken(10), ReactorInterest::READABLE)
        .expect("register READABLE");

    // Duplicate register on the same live socket must fail with AlreadyExists.
    assert_eq!(
        reactor
            .register_tcp_stream(&a, ReactorToken(99), ReactorInterest::READABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );

    let mut events = Vec::new();
    assert_eq!(
        reactor
            .poll(&mut events, Some(Duration::ZERO))
            .expect("poll idle readable"),
        0
    );

    // Switch to WRITABLE with a new token -> must report writable only under token 11.
    reactor
        .reregister_tcp_stream(&a, ReactorToken(11), ReactorInterest::WRITABLE)
        .expect("reregister WRITABLE");
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll writable");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, ReactorToken(11));
    assert!(events[0].writable);
    assert!(!events[0].readable);

    // Make `a` readable as well, then switch to BOTH -> single coalesced event with both flags.
    b.write_all(b"ready-now").expect("peer write");
    reactor
        .reregister_tcp_stream(&a, ReactorToken(12), ReactorInterest::BOTH)
        .expect("reregister BOTH");

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut saw_both = false;
    while Instant::now() < deadline {
        reactor
            .poll(&mut events, Some(Duration::from_millis(100)))
            .expect("poll BOTH");
        if let Some(ev) = events.iter().find(|e| e.token == ReactorToken(12))
            && ev.readable
            && ev.writable
        {
            assert_eq!(events.len(), 1, "events for same token must be coalesced");
            saw_both = true;
            break;
        }
        thread::sleep(Duration::from_millis(1));
    }
    assert!(saw_both, "expected single event with readable && writable");

    // Disarming via EMPTY must suppress events while keeping the registration alive.
    reactor
        .reregister_tcp_stream(&a, ReactorToken(13), ReactorInterest::EMPTY)
        .expect("reregister EMPTY");
    assert_eq!(
        reactor
            .poll(&mut events, Some(Duration::ZERO))
            .expect("poll EMPTY"),
        0
    );

    // Re-arming via READABLE must immediately surface buffered data under token 14.
    reactor
        .reregister_tcp_stream(&a, ReactorToken(14), ReactorInterest::READABLE)
        .expect("re-arm READABLE");
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll re-armed READABLE");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, ReactorToken(14));
    assert!(events[0].readable);
    assert!(!events[0].writable);

    // Deregistering stops all further events even while data remains unread.
    reactor.deregister_tcp_stream(&a).expect("deregister a");
    assert_eq!(
        reactor
            .poll(&mut events, Some(Duration::ZERO))
            .expect("poll after deregister"),
        0
    );

    // Second deregister is idempotent; reregister on unregistered socket returns NotFound.
    reactor
        .deregister_tcp_stream(&a)
        .expect("idempotent second deregister");
    assert_eq!(
        reactor
            .reregister_tcp_stream(&a, ReactorToken(15), ReactorInterest::READABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::NotFound
    );
}

#[test]
fn poll_clears_events_and_honors_zero_and_short_timeouts() {
    let reactor = OsReactor::new().expect("create reactor");

    let mut events = vec![ReactorEvent {
        token: ReactorToken(999),
        readable: true,
        writable: true,
        hangup: true,
        error: true,
    }];

    // Zero timeout must clear `events` and return immediately.
    let start_zero = Instant::now();
    let n = reactor
        .poll(&mut events, Some(Duration::ZERO))
        .expect("zero timeout poll");
    assert_eq!(n, 0);
    assert!(events.is_empty(), "poll must clear events before filling");
    assert!(
        start_zero.elapsed() < Duration::from_millis(50),
        "Duration::ZERO poll blocked unexpectedly"
    );

    // Sub-millisecond timeout must complete cleanly without error.
    let n_sub = reactor
        .poll(&mut events, Some(Duration::from_micros(500)))
        .expect("sub-ms timeout poll");
    assert_eq!(n_sub, 0);
    assert!(events.is_empty());

    // Short timeout (35ms) must block for roughly the requested interval.
    let start_short = Instant::now();
    let n_short = reactor
        .poll(&mut events, Some(Duration::from_millis(35)))
        .expect("short timeout poll");
    let elapsed = start_short.elapsed();
    assert_eq!(n_short, 0);
    assert!(events.is_empty());
    assert!(
        elapsed >= Duration::from_millis(20),
        "short timeout returned way too early: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(1),
        "short timeout overran excessively: {elapsed:?}"
    );
}

#[test]
fn deregister_token_cleans_up_already_dropped_socket() {
    let reactor = OsReactor::new().expect("create reactor");
    let (stream, _peer) = connected_nonblocking_tcp_pair();

    reactor
        .register_tcp_stream(&stream, ReactorToken(777), ReactorInterest::READABLE)
        .expect("register stream");

    // Drop stream WITHOUT deregistering first.
    drop(stream);

    // Safe token cleanup must succeed even though OS descriptor is already closed.
    reactor
        .deregister_token(ReactorToken(777))
        .expect("deregister_token on dropped stream");

    // Reactor must remain completely healthy for subsequent registrations.
    let (mut c2, s2) = connected_nonblocking_tcp_pair();
    reactor
        .register_tcp_stream(&s2, ReactorToken(778), ReactorInterest::READABLE)
        .expect("register replacement stream");
    c2.write_all(b"ok").expect("write replacement");

    let mut events = Vec::new();
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll replacement stream");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, ReactorToken(778));
    assert!(events[0].readable);

    reactor
        .deregister_tcp_stream(&s2)
        .expect("deregister replacement stream");
}

#[test]
fn high_concurrency_64_tcp_pairs_multiplexed() {
    const NUM_CONNS: usize = 64;
    const PAYLOAD_LEN: usize = 4096;

    let reactor = OsReactor::new().expect("create reactor");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind stress listener");
    let addr = listener.local_addr().expect("stress listener addr");
    listener
        .set_nonblocking(true)
        .expect("set stress listener nonblocking");

    const LISTENER_TOKEN: ReactorToken = ReactorToken(0);
    reactor
        .register_tcp_listener(&listener, LISTENER_TOKEN, ReactorInterest::READABLE)
        .expect("register stress listener");

    // Spawn 64 concurrent client threads connecting, sending a unique 4 KiB payload, shutting down
    // their write half, and verifying the exact echoed 4 KiB reply.
    let mut client_handles = Vec::with_capacity(NUM_CONNS);
    for id in 0..NUM_CONNS {
        client_handles.push(thread::spawn(move || {
            let mut payload = vec![0u8; PAYLOAD_LEN];
            for (i, byte) in payload.iter_mut().enumerate() {
                *byte = ((id * 31 + i * 17) & 0xff) as u8;
            }
            let mut stream = TcpStream::connect(addr).expect("client connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .expect("set read timeout");
            stream
                .set_write_timeout(Some(Duration::from_secs(10)))
                .expect("set write timeout");
            stream.write_all(&payload).expect("client write payload");
            stream
                .shutdown(Shutdown::Write)
                .expect("client shutdown write");

            let mut echoed = Vec::with_capacity(PAYLOAD_LEN);
            stream
                .read_to_end(&mut echoed)
                .expect("client read echoed payload");
            assert_eq!(
                echoed.len(),
                PAYLOAD_LEN,
                "conn {id} received wrong echo length"
            );
            assert_eq!(echoed, payload, "conn {id} payload mismatch");
        }));
    }

    struct ServerConn {
        stream: TcpStream,
        buf: Vec<u8>,
        write_offset: usize,
        read_eof: bool,
        interest: ReactorInterest,
    }

    let mut conns: HashMap<ReactorToken, ServerConn> = HashMap::with_capacity(NUM_CONNS);
    let mut next_token: u64 = 1;
    let mut completed = 0usize;
    let mut events = Vec::with_capacity(128);
    let deadline = Instant::now() + Duration::from_secs(15);

    while completed < NUM_CONNS {
        assert!(
            Instant::now() < deadline,
            "timed out multiplexing 64 TCP connections: completed={completed}, active={}",
            conns.len()
        );

        reactor
            .poll(&mut events, Some(Duration::from_millis(200)))
            .expect("poll stress reactor");

        for ev in &events {
            if ev.token == LISTENER_TOKEN {
                loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream
                                .set_nonblocking(true)
                                .expect("set accepted stream nonblocking");
                            let tok = ReactorToken(next_token);
                            next_token += 1;
                            reactor
                                .register_tcp_stream(&stream, tok, ReactorInterest::READABLE)
                                .expect("register accepted stream");
                            conns.insert(
                                tok,
                                ServerConn {
                                    stream,
                                    buf: Vec::with_capacity(PAYLOAD_LEN),
                                    write_offset: 0,
                                    read_eof: false,
                                    interest: ReactorInterest::READABLE,
                                },
                            );
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => panic!("listener accept error: {e}"),
                    }
                }
                continue;
            }

            let Some(conn) = conns.get_mut(&ev.token) else {
                continue;
            };

            if (ev.readable || ev.hangup) && !conn.read_eof {
                let mut tmp = [0u8; 2048];
                loop {
                    match conn.stream.read(&mut tmp) {
                        Ok(0) => {
                            conn.read_eof = true;
                            break;
                        }
                        Ok(n) => conn.buf.extend_from_slice(&tmp[..n]),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => panic!("server read error on {:?}: {e}", ev.token),
                    }
                }
            }

            if ev.writable && conn.write_offset < conn.buf.len() {
                loop {
                    if conn.write_offset >= conn.buf.len() {
                        break;
                    }
                    match conn.stream.write(&conn.buf[conn.write_offset..]) {
                        Ok(0) => break,
                        Ok(n) => conn.write_offset += n,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => panic!("server write error on {:?}: {e}", ev.token),
                    }
                }
            }

            // If we have received EOF and echoed every byte back, close and deregister.
            if conn.read_eof && conn.write_offset == conn.buf.len() {
                reactor
                    .deregister_tcp_stream(&conn.stream)
                    .expect("deregister completed conn");
                let _ = conn.stream.shutdown(Shutdown::Both);
                conns.remove(&ev.token);
                completed += 1;
                continue;
            }

            // Update desired interest based on remaining read/write work.
            let mut desired = ReactorInterest::EMPTY;
            if !conn.read_eof {
                desired |= ReactorInterest::READABLE;
            }
            if conn.write_offset < conn.buf.len() {
                desired |= ReactorInterest::WRITABLE;
            }
            if desired != conn.interest {
                reactor
                    .reregister_tcp_stream(&conn.stream, ev.token, desired)
                    .expect("reregister conn interest");
                conn.interest = desired;
            }
        }
    }

    reactor
        .deregister_tcp_listener(&listener)
        .expect("deregister stress listener");

    for handle in client_handles {
        handle.join().expect("client thread failed");
    }
    assert_eq!(completed, NUM_CONNS);
    assert!(conns.is_empty());
}

#[cfg(unix)]
#[test]
fn unix_as_fd_and_raw_fd_registration() {
    use std::os::fd::AsRawFd;

    let reactor = OsReactor::new().expect("create reactor");
    let (mut client, mut server) = connected_nonblocking_tcp_pair();

    // Negative raw FD must be rejected with InvalidInput.
    assert_eq!(
        reactor
            .register_raw_fd(-1, ReactorToken(1), ReactorInterest::READABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidInput
    );
    assert_eq!(
        reactor.deregister_raw_fd(-1).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );

    // Register via `AsFd`, then reregister via `register_raw_fd`/`reregister_raw_fd`.
    reactor
        .register_fd(&server, ReactorToken(50), ReactorInterest::READABLE)
        .expect("register_fd");

    client.write_all(b"unix-fd").expect("write unix-fd");
    let mut events = Vec::new();
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll AsFd");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, ReactorToken(50));
    assert!(events[0].readable);

    reactor
        .reregister_raw_fd(
            server.as_raw_fd(),
            ReactorToken(51),
            ReactorInterest::WRITABLE,
        )
        .expect("reregister_raw_fd");
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll reregistered raw fd");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, ReactorToken(51));
    assert!(events[0].writable);

    let mut buf = [0u8; 16];
    let got = server.read(&mut buf).expect("read unix-fd");
    assert_eq!(&buf[..got], b"unix-fd");

    reactor.deregister_fd(&server).expect("deregister_fd");
}

#[test]
fn deregister_token_with_live_try_clone_does_not_leak_epoll_watch() {
    let reactor = OsReactor::new().expect("create reactor");
    let (mut peer, stream) = connected_nonblocking_tcp_pair();
    let cloned = stream.try_clone().expect("try_clone tcp stream");

    let tok = ReactorToken(0x1234_5678_9abc_def0);
    reactor
        .register_tcp_stream(&stream, tok, ReactorInterest::READABLE)
        .expect("register stream");

    // Drop the originally registered handle while `cloned` keeps the open file description alive.
    drop(stream);

    // Deregistering by token must remove the kernel watch via the reactor-owned duplicate FD
    // even though the caller's original FD was already closed.
    reactor
        .deregister_token(tok)
        .expect("deregister_token after drop with live try_clone");

    // Peer writes data that arrives on the still-open file description (`cloned`).
    peer.write_all(b"should-not-trigger-reactor")
        .expect("peer write");

    let mut events = Vec::new();
    let n = reactor
        .poll(&mut events, Some(Duration::from_millis(25)))
        .expect("poll must not report leaked watch events");
    assert_eq!(
        n, 0,
        "leaked epoll/kqueue watch fired after deregister_token: {events:?}"
    );
    assert!(events.is_empty());

    // Confirm data actually arrived on `cloned` (proving the open file description stayed alive).
    let mut buf = [0u8; 32];
    let mut got = 0usize;
    let deadline = Instant::now() + Duration::from_secs(2);
    while got < 26 && Instant::now() < deadline {
        match (&cloned).read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("unexpected read on cloned stream: {e}"),
        }
    }
    assert_eq!(&buf[..got], b"should-not-trigger-reactor");
}

#[test]
fn duplicate_register_after_empty_returns_already_exists() {
    let reactor = OsReactor::new().expect("create reactor");
    let (mut peer, stream) = connected_nonblocking_tcp_pair();

    // Register initially with EMPTY interest (inactive in kernel).
    reactor
        .register_tcp_stream(&stream, ReactorToken(401), ReactorInterest::EMPTY)
        .expect("register EMPTY");

    // Duplicate register with active interest MUST fail with AlreadyExists rather than silently
    // replacing the token.
    assert_eq!(
        reactor
            .register_tcp_stream(&stream, ReactorToken(402), ReactorInterest::READABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );
    assert_eq!(
        reactor
            .register_tcp_stream(&stream, ReactorToken(403), ReactorInterest::EMPTY)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );

    // Also verify reregistering active -> EMPTY then calling register() returns AlreadyExists.
    reactor
        .reregister_tcp_stream(&stream, ReactorToken(404), ReactorInterest::READABLE)
        .expect("reregister READABLE");
    reactor
        .reregister_tcp_stream(&stream, ReactorToken(405), ReactorInterest::EMPTY)
        .expect("reregister back to EMPTY");
    assert_eq!(
        reactor
            .register_tcp_stream(&stream, ReactorToken(406), ReactorInterest::READABLE)
            .unwrap_err()
            .kind(),
        io::ErrorKind::AlreadyExists
    );

    // Re-arming via reregister still works and delivers events cleanly.
    peer.write_all(b"ping").expect("peer write");
    reactor
        .reregister_tcp_stream(&stream, ReactorToken(407), ReactorInterest::READABLE)
        .expect("re-arm via reregister");
    let mut events = Vec::new();
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll re-armed");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, ReactorToken(407));
    assert!(events[0].readable);

    reactor
        .deregister_tcp_stream(&stream)
        .expect("deregister stream");
}

#[test]
fn full_64bit_tokens_and_concurrent_deregister_discard_stale_events() {
    let reactor = OsReactor::new().expect("create reactor");
    let (mut peer, stream) = connected_nonblocking_tcp_pair();

    let high_tok_1 = ReactorToken(0xdead_beef_cafe_0001);
    let high_tok_2 = ReactorToken(0xface_feed_babe_0002);

    reactor
        .register_tcp_stream(&stream, high_tok_1, ReactorInterest::READABLE)
        .expect("register high 64-bit token");
    peer.write_all(b"hi").expect("write hi");

    let mut events = Vec::new();
    let n = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll high token 1");
    assert_eq!(n, 1);
    assert_eq!(events[0].token, high_tok_1);

    // Reregister under a different high 64-bit token; subsequent polls must report ONLY the new
    // token and never the stale token.
    reactor
        .reregister_tcp_stream(&stream, high_tok_2, ReactorInterest::READABLE)
        .expect("reregister high token 2");
    let n2 = reactor
        .poll(&mut events, Some(Duration::from_secs(2)))
        .expect("poll high token 2");
    assert_eq!(n2, 1);
    assert_eq!(events[0].token, high_tok_2);

    // Disarming via EMPTY must suppress events even while unread bytes remain buffered.
    reactor
        .reregister_tcp_stream(&stream, high_tok_2, ReactorInterest::EMPTY)
        .expect("disarm to EMPTY");
    let n3 = reactor
        .poll(&mut events, Some(Duration::from_millis(15)))
        .expect("poll after disarm");
    assert_eq!(n3, 0);

    reactor
        .deregister_tcp_stream(&stream)
        .expect("deregister stream");
}
