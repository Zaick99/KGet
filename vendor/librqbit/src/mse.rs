//! KGet: Message Stream Encryption (MSE, also called PE), the encryption every
//! major BitTorrent client supports. Only the side that opens the connection.
//!
//! Some networks recognise plain BitTorrent connections and let only their
//! first kilobytes through: the peers stay connected, but no data arrives.
//! Only full RC4 is offered, since "header only" leaves the rest recognisable.
//! This hides the protocol from such filters; it is not meant to keep secrets.
//!
//! Specification: <https://wiki.vuze.com/w/Message_Stream_Encryption>

use std::{
    io::IoSliceMut,
    pin::Pin,
    task::{Context, Poll, ready},
};

use anyhow::{Context as _, bail};
use librqbit_core::hash_id::Id20;
use num_bigint::BigUint;
use sha1w::{ISha1, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::{
    type_aliases::{BoxAsyncReadVectored, BoxAsyncWrite},
    vectored_traits::AsyncReadVectored,
};

const PRIME: &[u8; 192] = b"FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1\
29024E088A67CC74020BBEA63B139B22514A08798E3404DD\
EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245\
E485B576625E7EC6F44C42E9A63A36210000000000090563";
const KEY_LEN: usize = 96;
const MAX_PAD: usize = 512;
/// The verification constant: what both sides look for in the other's stream.
const VC: [u8; 8] = [0; 8];
const CRYPTO_RC4: u32 = 2;
/// How a connection without encryption starts.
const PLAIN_START: &[u8] = b"\x13BitTorrent protocol";

struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    /// The key is hashed and the first 1024 bytes are skipped, as MSE asks.
    fn new(label: &[u8], secret: &[u8], skey: &[u8]) -> Self {
        let key = sha1(&[label, secret, skey]);
        let mut s = [0u8; 256];
        for (b, i) in s.iter_mut().zip(0u8..=255) {
            *b = i;
        }
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, j as usize);
        }
        let mut rc4 = Self { s, i: 0, j: 0 };
        rc4.apply(&mut [0u8; 1024]);
        rc4
    }

    fn apply(&mut self, data: &mut [u8]) {
        for b in data {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[self.i as usize]);
            self.s.swap(self.i as usize, self.j as usize);
            let k = self.s[self.i as usize].wrapping_add(self.s[self.j as usize]);
            *b ^= self.s[k as usize];
        }
    }
}

fn sha1(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = Sha1::new();
    for p in parts {
        h.update(p);
    }
    h.finish()
}

fn to_key_bytes(n: &BigUint) -> [u8; KEY_LEN] {
    let bytes = n.to_bytes_be();
    let mut out = [0u8; KEY_LEN];
    out[KEY_LEN - bytes.len()..].copy_from_slice(&bytes);
    out
}

/// A Diffie-Hellman key pair.
struct KeyPair {
    prime: BigUint,
    private: BigUint,
    public: [u8; KEY_LEN],
}

impl KeyPair {
    fn new() -> anyhow::Result<Self> {
        let prime = BigUint::parse_bytes(PRIME, 16).context("bug: MSE prime")?;
        let private = BigUint::from_bytes_be(&rand::random::<[u8; 20]>());
        let public = to_key_bytes(&BigUint::from(2u8).modpow(&private, &prime));
        Ok(Self {
            prime,
            private,
            public,
        })
    }

    fn secret(&self, theirs: &[u8; KEY_LEN]) -> [u8; KEY_LEN] {
        to_key_bytes(&BigUint::from_bytes_be(theirs).modpow(&self.private, &self.prime))
    }
}

fn random_pad() -> Vec<u8> {
    let len = rand::random::<u16>() as usize % (MAX_PAD + 1);
    (0..len).map(|_| rand::random()).collect()
}

/// Agrees on a key with the peer at the other end and returns the connection
/// wrapped in it. An error means the peer does not speak MSE (or is not
/// interested in this torrent); the connection can't be used any more then.
pub(crate) async fn encrypt_outgoing(
    mut read: BoxAsyncReadVectored,
    mut write: BoxAsyncWrite,
    info_hash: Id20,
) -> anyhow::Result<(BoxAsyncReadVectored, BoxAsyncWrite)> {
    let keys = KeyPair::new()?;
    let mut hello = keys.public.to_vec();
    hello.extend(random_pad());
    write.write_all(&hello).await?;

    let mut theirs = [0u8; KEY_LEN];
    let (start, rest) = theirs.split_at_mut(PLAIN_START.len());
    read.read_exact(start).await?;
    if start == PLAIN_START {
        bail!("the peer answered without encryption");
    }
    read.read_exact(rest).await?;
    let secret = keys.secret(&theirs);
    let skey = &info_hash.0;
    let mut encrypt = Rc4::new(b"keyA", &secret, skey);
    let mut decrypt = Rc4::new(b"keyB", &secret, skey);

    let mut request = sha1(&[b"req1", &secret]).to_vec();
    let (req2, req3) = (sha1(&[b"req2", skey]), sha1(&[b"req3", &secret]));
    request.extend(req2.iter().zip(req3).map(|(a, b)| a ^ b));
    let mut offer = VC.to_vec();
    offer.extend(CRYPTO_RC4.to_be_bytes());
    offer.extend([0, 0]); // no padding
    offer.extend([0, 0]); // the BitTorrent handshake follows as normal data
    encrypt.apply(&mut offer);
    request.extend(offer);
    write.write_all(&request).await?;

    // Their padding has no length field: the answer starts where VC appears.
    let mut expected = VC;
    decrypt.apply(&mut expected);
    let mut window = [0u8; VC.len()];
    read.read_exact(&mut window).await?;
    let mut skipped = 0;
    while window != expected {
        if skipped == MAX_PAD {
            bail!("the peer did not answer the encryption request");
        }
        skipped += 1;
        window.rotate_left(1);
        read.read_exact(&mut window[VC.len() - 1..]).await?;
    }
    let mut answer = [0u8; 6];
    read.read_exact(&mut answer).await?;
    decrypt.apply(&mut answer);
    let [a, b, c, d, pad_hi, pad_lo] = answer;
    if u32::from_be_bytes([a, b, c, d]) != CRYPTO_RC4 {
        bail!("the peer chose an encryption we did not offer");
    }
    let pad_len = u16::from_be_bytes([pad_hi, pad_lo]) as usize;
    if pad_len > MAX_PAD {
        bail!("the peer sent an invalid padding length");
    }
    let mut pad = vec![0u8; pad_len];
    read.read_exact(&mut pad).await?;
    decrypt.apply(&mut pad);

    Ok((
        Box::new(Rc4Reader {
            inner: read,
            rc4: decrypt,
        }),
        Box::new(Rc4Writer {
            inner: write,
            rc4: encrypt,
            pending: Vec::new(),
            written: 0,
        }),
    ))
}

struct Rc4Reader {
    inner: BoxAsyncReadVectored,
    rc4: Rc4,
}

impl AsyncRead for Rc4Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        this.rc4.apply(&mut buf.filled_mut()[before..]);
        Poll::Ready(Ok(()))
    }
}

impl AsyncReadVectored for Rc4Reader {
    fn poll_read_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        vec: &mut [IoSliceMut<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        let len = ready!(Pin::new(&mut this.inner).poll_read_vectored(cx, vec))?;
        let mut left = len;
        for slice in vec {
            let n = left.min(slice.len());
            this.rc4.apply(&mut slice[..n]);
            left -= n;
        }
        Poll::Ready(Ok(len))
    }
}

/// Takes new data only once the previous is written: no one flushes these
/// streams, so nothing may stay behind in `pending` after a write returns.
struct Rc4Writer {
    inner: BoxAsyncWrite,
    rc4: Rc4,
    pending: Vec<u8>,
    written: usize,
}

impl AsyncWrite for Rc4Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let this = self.get_mut();
        if data.is_empty() {
            return Poll::Ready(Ok(0));
        }
        // After Pending the caller comes back with the same data, which is
        // already encrypted in `pending`.
        if this.pending.is_empty() {
            this.pending.extend_from_slice(data);
            this.rc4.apply(&mut this.pending);
            this.written = 0;
        }
        while this.written < this.pending.len() {
            let n =
                ready!(Pin::new(&mut this.inner).poll_write(cx, &this.pending[this.written..]))?;
            if n == 0 {
                return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
            }
            this.written += n;
        }
        let len = this.pending.len();
        this.pending.clear();
        Poll::Ready(Ok(len))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vectored_traits::{AsyncReadVectoredExt, AsyncReadVectoredIntoCompat};
    use tokio::io::{DuplexStream, duplex};

    fn boxed(stream: DuplexStream) -> (BoxAsyncReadVectored, BoxAsyncWrite) {
        let (r, w) = tokio::io::split(stream);
        (Box::new(r.into_vectored_compat()), Box::new(w))
    }

    /// The published test vector of RC4 with the key "Key".
    #[test]
    fn rc4_matches_a_known_vector() {
        let mut s = [0u8; 256];
        for (b, i) in s.iter_mut().zip(0u8..=255) {
            *b = i;
        }
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(b"Key"[i % 3]);
            s.swap(i, j as usize);
        }
        let mut data = *b"Plaintext";
        Rc4 { s, i: 0, j: 0 }.apply(&mut data);
        assert_eq!(data, [0xBB, 0xF3, 0x16, 0xE8, 0xD9, 0x40, 0xAF, 0x0A, 0xD3]);
    }

    /// The other side of `encrypt_outgoing`: returns its two ciphers.
    async fn accept(stream: &mut DuplexStream, skey: &[u8], pad: usize) -> (Rc4, Rc4) {
        let keys = KeyPair::new().unwrap();
        let mut theirs = [0u8; KEY_LEN];
        stream.read_exact(&mut theirs).await.unwrap();
        let mut hello = keys.public.to_vec();
        hello.extend(vec![0xAA; pad]);
        stream.write_all(&hello).await.unwrap();
        let secret = keys.secret(&theirs);
        let mut window = [0u8; 20];
        stream.read_exact(&mut window).await.unwrap();
        while window != sha1(&[b"req1", &secret]) {
            window.rotate_left(1);
            stream.read_exact(&mut window[19..]).await.unwrap();
        }
        let mut rest = [0u8; 20 + 16];
        stream.read_exact(&mut rest).await.unwrap();
        let mut decrypt = Rc4::new(b"keyA", &secret, skey);
        let mut encrypt = Rc4::new(b"keyB", &secret, skey);
        decrypt.apply(&mut rest[20..]);
        assert_eq!(rest[20..], [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0]);
        let mut answer = vec![0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 3, 7, 7, 7];
        encrypt.apply(&mut answer);
        stream.write_all(&answer).await.unwrap();
        (decrypt, encrypt)
    }

    #[tokio::test]
    async fn data_survives_in_both_directions() {
        for pad in [0, 1, MAX_PAD] {
            // Smaller than the messages, so writes and reads come in parts.
            let (ours, mut peer) = duplex(1000);
            let (r, w) = boxed(ours);
            let hash = Id20::new([5; 20]);
            let (streams, (mut decrypt, mut encrypt)) = tokio::join!(
                encrypt_outgoing(r, w, hash),
                accept(&mut peer, &hash.0, pad)
            );
            let (mut r, mut w) = streams.unwrap();

            let sent: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();
            let mut got = vec![0u8; sent.len()];
            let (a, b) = tokio::join!(w.write_all(&sent), peer.read_exact(&mut got));
            a.unwrap();
            b.unwrap();
            assert_ne!(got, sent, "the data went out unencrypted");
            decrypt.apply(&mut got);
            assert_eq!(got, sent);

            let mut reply = sent.clone();
            encrypt.apply(&mut reply);
            let read = async {
                let mut all = Vec::new();
                while all.len() < sent.len() {
                    let (mut x, mut y) = ([0u8; 300], [0u8; 500]);
                    let n = r
                        .read_vectored(&mut [IoSliceMut::new(&mut x), IoSliceMut::new(&mut y)])
                        .await
                        .unwrap();
                    all.extend([&x[..], &y[..]].concat().into_iter().take(n));
                }
                all
            };
            let (w, all) = tokio::join!(peer.write_all(&reply), read);
            w.unwrap();
            assert_eq!(all, sent);
        }
    }

    #[tokio::test]
    async fn a_peer_without_encryption_is_an_error() {
        let (ours, mut peer) = duplex(4096);
        let (r, w) = boxed(ours);
        peer.write_all(PLAIN_START).await.unwrap();
        assert!(encrypt_outgoing(r, w, Id20::new([1; 20])).await.is_err());

        let (ours, peer) = duplex(4096);
        let (r, w) = boxed(ours);
        drop(peer);
        assert!(encrypt_outgoing(r, w, Id20::new([1; 20])).await.is_err());
    }
}
