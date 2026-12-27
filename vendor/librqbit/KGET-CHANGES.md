# librqbit 9.0.1, changed for KGet

A copy of [librqbit 9.0.1](https://crates.io/crates/librqbit/9.0.1) by Igor Katson and contributors, Apache-2.0
(see `LICENSE`). The examples, the web UI and the test resources are left out. 9.1.0 has the same problem.

## Why

Some networks recognise plain BitTorrent connections and let only their first kilobytes through. librqbit has no
encryption, so there its peers stay connected and send nothing.

A peer that chokes us discards the requests we sent it (BEP 3). librqbit kept counting them as outstanding, so when
the peer unchoked us there was no room for new requests: that peer was never asked for anything again. Once this had
happened with every peer, the download stayed at 0 B/s with all of them connected. The 10 second read timeout hid part
of it by dropping the peers, which were then retried later and later.

## What changed

All changes are marked with `KGet:` in the source.

- `mse.rs` (new), `peer_connection.rs`: outgoing connections use Message Stream Encryption (RC4); a peer that does not
  support it, or says nothing for 5 seconds, is connected again without. Incoming connections are accepted only without encryption, as before.
- `torrent_state/live/mod.rs`, `torrent_state/live/peer/mod.rs`
  - after an unchoke, the requests still outstanding are sent again; a peer that chokes and unchokes us over and over
    without sending data is disconnected;
  - a peer that chokes us for 10 seconds gives its pieces back to the queue, and stays connected;
  - a peer that does not choke us but sends nothing we asked for in 20 seconds is disconnected;
  - chunks are no longer requested for a piece that now belongs to another peer.
- `peer_connection.rs`, `session.rs`
  - the handshake and the first message after it must arrive within 10 seconds, whatever `read_write_timeout` is.
- `Cargo.toml`: the examples are removed, `num-bigint` is added.

## Tests

`cargo test --lib` in a copy of this folder, with the `resources` folder of the original crate added.
