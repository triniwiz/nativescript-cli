//! The SRP-6a variant Apple uses to check a password without sending it.

use anyhow::{Result, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use num_bigint::BigUint;
use sha2::{Digest, Sha256};

const SIZE: usize = 256;
const GENERATOR: u32 = 2;
/// The 2048-bit group of RFC 5054.
const PRIME: &str = "ac6bdb41324a9a9bf166de5e1389582faf72b6651987ee07fc3192943db56050a37329cbb4a099ed8193e0757767a13dd52312ab4b03310dcd7f48a9da04fd50e8083969edb767b0cf6095179a163ab3661a05fbd5faaae82918a9962f0b93b855f97993ec975eeaa80d740adbf4ff747359d041d5c33ea71d281e446b14773bca97b43a23fb801676bd207a436c6481f1d2b9078717461a5b9d32e688f87748544523b524b0d57d5ea77a2775d2ecfa032cfbdbf52fb3786160279004e57ae6af874e7303ce53299ccc041c7bc308d82a5698f3a8d0c38271ae35f8e9dbfbb694b5c803d89f7ae435de236d525f54759b65e372fcd68ef20fa7111f9e4aff73";

fn hash(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    parts.iter().for_each(|part| hasher.update(part));
    hasher.finalize().into()
}

fn number(bytes: &[u8]) -> BigUint {
    BigUint::from_bytes_be(bytes)
}

fn padded(value: &BigUint) -> Vec<u8> {
    let bytes = value.to_bytes_be();
    let mut out = vec![0; SIZE.saturating_sub(bytes.len())];
    out.extend(bytes);
    out
}

pub struct Client {
    prime: BigUint,
    secret: BigUint,
    public: BigUint,
}

#[derive(Debug, PartialEq)]
pub struct Proof {
    pub m1: String,
    pub m2: String,
}

impl Client {
    pub fn new() -> Result<Self> {
        let mut secret = [0; SIZE];
        getrandom::fill(&mut secret)?;
        Ok(Self::with_secret(&secret))
    }

    fn with_secret(secret: &[u8]) -> Self {
        let prime = BigUint::parse_bytes(PRIME.as_bytes(), 16).expect("the prime is hexadecimal");
        let secret = number(secret);
        let public = BigUint::from(GENERATOR).modpow(&secret, &prime);
        Self { prime, secret, public }
    }

    pub fn public(&self) -> String {
        BASE64_STANDARD.encode(self.public.to_bytes_be())
    }

    pub fn prove(
        &self,
        user: &str,
        password: &str,
        protocol: &str,
        salt: &[u8],
        iterations: u32,
        server: &[u8],
    ) -> Result<Proof> {
        let digest = hash(&[password.as_bytes()]);
        let secret = match protocol {
            "s2k" => digest.to_vec(),
            "s2k_fo" => crate::fsx::hex(&digest).into_bytes(),
            other => bail!("Unsupported protocol {other}"),
        };
        let mut derived = [0; 32];
        pbkdf2::pbkdf2_hmac::<Sha256>(&secret, salt, iterations, &mut derived);

        let (prime, server) = (&self.prime, number(server));
        let generator = BigUint::from(GENERATOR);
        let scramble = number(&hash(&[&padded(&self.public), &padded(&server)]));
        if &server % prime == BigUint::ZERO || scramble == BigUint::ZERO {
            bail!("Invalid server public key");
        }
        let multiplier = number(&hash(&[&prime.to_bytes_be(), &padded(&generator)]));
        let private = number(&hash(&[salt, &hash(&[b":", &derived])]));
        let verifier = generator.modpow(&private, prime) * multiplier % prime;
        let base = (&server % prime + prime - verifier) % prime;
        let shared = base.modpow(&(&self.secret + scramble * private), prime);
        let key = hash(&[&shared.to_bytes_be()]);

        let mut group = hash(&[&prime.to_bytes_be()]);
        let of_generator = hash(&[&padded(&generator)]);
        group.iter_mut().zip(of_generator).for_each(|(a, b)| *a ^= b);
        let public = self.public.to_bytes_be();
        let m1 = hash(&[
            &group,
            &hash(&[user.as_bytes()]),
            salt,
            &public,
            &server.to_bytes_be(),
            &key,
        ]);
        let m2 = hash(&[&public, &m1, &key]);
        Ok(Proof { m1: BASE64_STANDARD.encode(m1), m2: BASE64_STANDARD.encode(m2) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proofs_match_known_ones() {
        let client = Client::with_secret(&[0x5a; SIZE]);
        assert!(client.public().starts_with("P9Qra3rOpMegbuXlR1P/24bzPP+Uq6hOl49EmvI0aliB"));
        let salt: Vec<u8> = (0..16).map(|i| i * 0x11).collect();
        let prove = |protocol| {
            client.prove("someone@example.com", "p4ssword", protocol, &salt, 1000, &[0x3c; SIZE])
        };
        let proof = |m1: &str, m2: &str| Proof { m1: m1.into(), m2: m2.into() };
        assert_eq!(
            prove("s2k").unwrap(),
            proof(
                "6dwDZnU565Uss8e1sXjLtCV8FLqccO/r7Td1pmemAek=",
                "v+h6+igkJu5s4VUDQQt/aslWewoppgc8EPjgsFxpyLE="
            )
        );
        assert_eq!(
            prove("s2k_fo").unwrap(),
            proof(
                "ZgqfVJ57I0/mSY2bHSV2SpaI5kg0+toy4b4GU2ylBYU=",
                "+XXHopeDLLtCwRoZkWJlhe5v7hnqBJeEvQ6VD0s4dMI="
            )
        );
        assert!(prove("plain").is_err());
    }
}
