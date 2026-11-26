/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

mod cost;
mod gate;

use std::{fmt, str};

use encodify::base64::STANDARD;
use encodify::hex::decode_pair;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::wire::deserialize_parsed;

use cost::{MAX_VALUE_LEN, Unfit};

use gate::{
    SHA256_CRYPT_LEN, SHA512_CRYPT_LEN, b64_decode, is_bcrypt_format, is_bsdi_crypt, is_des_crypt,
    is_md5_crypt, is_sha_crypt, is_sha1_crypt, stored_verbatim,
};

const MASKED_PASSWORD: &str = "****";
const UNKNOWN_SCHEME_NAME: &str = "unknown password hash scheme name";
const MAX_IDENT_LEN: usize = 32;

#[derive(Clone, PartialEq, Eq)]
pub struct StalwartSecret(Box<str>);

#[derive(Clone, PartialEq, Eq)]
pub struct ClearPassword(Zeroizing<Box<str>>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceCredential {
    Hash(StalwartSecret),
    Cleartext(ClearPassword),
}

macro_rules! hash_schemes {
    ($($variant:ident => $name:literal,)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum HashScheme {
            $($variant,)*
        }

        impl HashScheme {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(HashScheme::$variant => $name,)*
                }
            }

            pub fn from_name(name: &str) -> Option<HashScheme> {
                hashify::map!(name.as_bytes(), HashScheme,
                    $($name => HashScheme::$variant,)*
                )
                .copied()
            }
        }
    };
}

hash_schemes! {
    Md5Crypt => "MD5-CRYPT",
    Sha256Crypt => "SHA256-CRYPT",
    Sha512Crypt => "SHA512-CRYPT",
    Sha1Crypt => "SHA1-CRYPT",
    Bcrypt => "BCRYPT",
    Argon2i => "ARGON2I",
    Argon2d => "ARGON2D",
    Argon2id => "ARGON2ID",
    Argon2 => "ARGON2",
    Pbkdf2Sha256 => "PBKDF2-SHA256",
    Pbkdf2Sha512 => "PBKDF2-SHA512",
    Scrypt => "SCRYPT",
    DesCrypt => "DES-CRYPT",
    BsdiCrypt => "BSDI-CRYPT",
    Crypt => "CRYPT",
    Md5 => "MD5",
    Sha => "SHA",
    Sha256 => "SHA256",
    Sha512 => "SHA512",
    Ssha => "SSHA",
    Ssha256 => "SSHA256",
    Ssha512 => "SSHA512",
    Plain => "PLAIN",
    Yescrypt => "YESCRYPT",
    GostYescrypt => "GOST-YESCRYPT",
    LibsodiumScrypt => "SCRYPT (libsodium)",
    BcryptSha256 => "BCRYPT-SHA256",
    Bcrypt2x => "BCRYPT-2X",
    Apr1 => "APR1-MD5",
    SunMd5 => "SUN-MD5",
    NtHash => "NTHASH",
    Pbkdf2Sha1 => "PBKDF2-SHA1",
    DovecotPbkdf2 => "PBKDF2 (Dovecot)",
    Smd5 => "SMD5",
    Sha384 => "SHA384",
    Ssha384 => "SSHA384",
    Ntlm => "NTLM",
    Lanman => "LANMAN",
    Md4 => "MD4",
    DigestMd5 => "DIGEST-MD5",
    CramMd5 => "CRAM-MD5",
    ScramSha1 => "SCRAM-SHA-1",
    ScramSha256 => "SCRAM-SHA-256",
    Otp => "OTP",
    Skey => "SKEY",
    Rpa => "RPA",
    Unknown => "unknown",
}

impl fmt::Display for HashScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for HashScheme {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for HashScheme {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserialize_parsed(deserializer, |name| {
            HashScheme::from_name(name).ok_or(UNKNOWN_SCHEME_NAME)
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchemeCarry {
    Hash,
    Cleartext,
    Never,
}

impl HashScheme {
    pub const fn carry(self) -> SchemeCarry {
        match self {
            HashScheme::Md5Crypt
            | HashScheme::Sha256Crypt
            | HashScheme::Sha512Crypt
            | HashScheme::Sha1Crypt
            | HashScheme::Bcrypt
            | HashScheme::Argon2i
            | HashScheme::Argon2d
            | HashScheme::Argon2id
            | HashScheme::Argon2
            | HashScheme::Pbkdf2Sha256
            | HashScheme::Pbkdf2Sha512
            | HashScheme::Scrypt
            | HashScheme::DesCrypt
            | HashScheme::Crypt
            | HashScheme::Md5
            | HashScheme::Sha
            | HashScheme::Sha256
            | HashScheme::Sha512
            | HashScheme::Ssha
            | HashScheme::Ssha256
            | HashScheme::Ssha512 => SchemeCarry::Hash,
            HashScheme::Plain => SchemeCarry::Cleartext,
            HashScheme::BsdiCrypt
            | HashScheme::Yescrypt
            | HashScheme::GostYescrypt
            | HashScheme::LibsodiumScrypt
            | HashScheme::BcryptSha256
            | HashScheme::Bcrypt2x
            | HashScheme::Apr1
            | HashScheme::SunMd5
            | HashScheme::NtHash
            | HashScheme::Pbkdf2Sha1
            | HashScheme::DovecotPbkdf2
            | HashScheme::Smd5
            | HashScheme::Sha384
            | HashScheme::Ssha384
            | HashScheme::Ntlm
            | HashScheme::Lanman
            | HashScheme::Md4
            | HashScheme::DigestMd5
            | HashScheme::CramMd5
            | HashScheme::ScramSha1
            | HashScheme::ScramSha256
            | HashScheme::Otp
            | HashScheme::Skey
            | HashScheme::Rpa
            | HashScheme::Unknown => SchemeCarry::Never,
        }
    }

    pub fn of(raw: &[u8]) -> Option<HashScheme> {
        let s = strip_nextcloud(str::from_utf8(raw).ok()?);
        if !s.starts_with('{') {
            return crypt_shape(s);
        }
        let (tag, body) = split_tag(s)?;
        let Some((name, encoding)) = Encoding::split(tag) else {
            return Some(HashScheme::Unknown);
        };
        let Some(&(scheme, kind)) = Tag::of(name) else {
            return Some(HashScheme::Unknown);
        };
        if !matches!(encoding, Encoding::Default) {
            return Some(scheme);
        }
        match kind {
            Tag::CryptFamily(prefix) if body.starts_with(prefix) => crypt_shape(body),
            Tag::CryptFamily(_) => {
                match split_crypt(body).and_then(|(ident, _)| CryptCheck::of(ident)) {
                    Some(&(inner, CryptCheck::Refused)) => Some(inner),
                    _ => Some(scheme),
                }
            }
            Tag::Pbkdf2 if body.starts_with("$pbkdf2") => crypt_shape(body),
            Tag::Md5 if body.starts_with("$1$") => crypt_shape(body),
            Tag::Crypt if body.starts_with('$') => crypt_shape(body),
            Tag::Crypt => Some(crypt_shape(body).unwrap_or(scheme)),
            _ => Some(scheme),
        }
    }
}

fn crypt_shape(s: &str) -> Option<HashScheme> {
    match s.as_bytes().first()? {
        b'$' => {
            let (ident, _) = split_crypt(s)?;
            Some(CryptCheck::of(ident).map_or(HashScheme::Unknown, |&(scheme, _)| scheme))
        }
        b'_' if is_bsdi_crypt(s) => Some(HashScheme::BsdiCrypt),
        _ if is_des_crypt(s) => Some(HashScheme::DesCrypt),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HashRefusal {
    #[error("password hash scheme {0} cannot be carried to Stalwart")]
    Unsupported(HashScheme),
    #[error("password hash of scheme {0} is malformed")]
    Malformed(HashScheme),
    #[error("password hash of scheme {0} is too costly for Stalwart to verify safely")]
    TooCostly(HashScheme),
    #[error("password value is longer than {} bytes", MAX_VALUE_LEN)]
    TooLong,
    #[error("password value is not a recognised hash")]
    Unrecognised,
    #[error("clear-text password would be taken for a hash by Stalwart")]
    AmbiguousCleartext,
    #[error("clear-text password equals the mask Stalwart reads as unchanged")]
    MaskedCleartext,
}

#[derive(Debug, Clone, Copy)]
enum Encoding {
    Default,
    Hex,
    Base64,
}

#[derive(Debug, Clone, Copy)]
enum Digest {
    Exact(usize),
    Salted(usize),
}

#[derive(Debug, Clone, Copy)]
enum CryptCheck {
    Md5,
    Sha256,
    Sha512,
    Sha1,
    Bcrypt,
    Argon2,
    Pbkdf2,
    Scrypt,
    Refused,
}

#[derive(Debug, Clone, Copy)]
enum Tag {
    CryptFamily(&'static str),
    Pbkdf2,
    Crypt,
    Md5,
    Digest(&'static str, Digest, Encoding),
    Plain,
    Refused,
}

impl StalwartSecret {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn checked(value: String) -> Result<StalwartSecret, HashRefusal> {
        if stored_verbatim(&value) {
            Ok(StalwartSecret(value.into_boxed_str()))
        } else {
            Err(HashRefusal::Unrecognised)
        }
    }

    fn scheme(&self) -> &str {
        let s = self.as_str();
        s.strip_prefix('{')
            .and_then(|rest| rest.split_once('}'))
            .or_else(|| s.strip_prefix('$').and_then(|rest| rest.split_once('$')))
            .map_or("", |(scheme, _)| scheme)
    }

    fn des(s: &str) -> Result<StalwartSecret, HashRefusal> {
        let mut out = String::with_capacity(s.len() + "{CRYPT}".len());
        out.push_str("{CRYPT}");
        out.push_str(s);
        StalwartSecret::checked(out)
    }

    fn crypt(s: &str) -> Result<StalwartSecret, HashRefusal> {
        let Some((ident, body)) = split_crypt(s) else {
            return Err(HashRefusal::Unrecognised);
        };
        let Some(&(scheme, check)) = CryptCheck::of(ident) else {
            return Err(HashRefusal::Unsupported(HashScheme::Unknown));
        };
        let fits = match check {
            CryptCheck::Md5 => Unfit::malformed_unless(is_md5_crypt(body)),
            CryptCheck::Sha256 => Unfit::malformed_unless(is_sha_crypt(body, SHA256_CRYPT_LEN))
                .and_then(|()| cost::sha_crypt(body)),
            CryptCheck::Sha512 => Unfit::malformed_unless(is_sha_crypt(body, SHA512_CRYPT_LEN))
                .and_then(|()| cost::sha_crypt(body)),
            CryptCheck::Sha1 => {
                Unfit::malformed_unless(is_sha1_crypt(body)).and_then(|()| cost::sha1_crypt(body))
            }
            CryptCheck::Bcrypt => {
                Unfit::malformed_unless(is_bcrypt_format(s)).and_then(|()| cost::bcrypt(body))
            }
            CryptCheck::Argon2 => cost::phc(s, ident).and_then(|hash| cost::argon2(&hash)),
            CryptCheck::Pbkdf2 => cost::phc(s, ident).and_then(|hash| cost::pbkdf2(&hash)),
            CryptCheck::Scrypt => cost::phc(s, ident).and_then(|hash| cost::scrypt(&hash)),
            CryptCheck::Refused => return Err(HashRefusal::Unsupported(scheme)),
        };
        fits.map_err(|unfit| unfit.refusal(scheme))?;
        StalwartSecret::checked(s.to_owned())
    }
}

impl fmt::Debug for StalwartSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "StalwartSecret({}, redacted)", self.scheme())
    }
}

impl ClearPassword {
    pub fn new(value: &str) -> Result<ClearPassword, HashRefusal> {
        if value.is_empty() {
            Err(HashRefusal::Malformed(HashScheme::Plain))
        } else if value == MASKED_PASSWORD {
            Err(HashRefusal::MaskedCleartext)
        } else if stored_verbatim(value) {
            Err(HashRefusal::AmbiguousCleartext)
        } else {
            Ok(ClearPassword(Zeroizing::new(value.into())))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn decode(body: &str, encoding: Encoding) -> Result<ClearPassword, HashRefusal> {
        let decoded;
        let value = match encoding {
            Encoding::Default => body,
            encoding => {
                decoded = encoding
                    .decode(body)
                    .and_then(|bytes| String::from_utf8(bytes).ok())
                    .ok_or(HashRefusal::Malformed(HashScheme::Plain))?;
                decoded.as_str()
            }
        };
        ClearPassword::new(value)
    }
}

impl ZeroizeOnDrop for ClearPassword {}

impl fmt::Debug for ClearPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClearPassword(redacted)")
    }
}

impl TryFrom<&[u8]> for SourceCredential {
    type Error = HashRefusal;

    fn try_from(raw: &[u8]) -> Result<SourceCredential, HashRefusal> {
        if raw.len() > MAX_VALUE_LEN {
            return Err(HashRefusal::TooLong);
        }
        let s = str::from_utf8(raw).map_err(|_| HashRefusal::Unrecognised)?;
        let s = strip_nextcloud(s);
        match s.as_bytes().first() {
            None => Err(HashRefusal::Unrecognised),
            Some(b'{') => SourceCredential::tagged(s),
            Some(b'$') => StalwartSecret::crypt(s).map(SourceCredential::Hash),
            Some(b'_') if is_bsdi_crypt(s) => Err(HashRefusal::Unsupported(HashScheme::BsdiCrypt)),
            Some(_) if is_des_crypt(s) => StalwartSecret::des(s).map(SourceCredential::Hash),
            Some(_) => Err(HashRefusal::Unrecognised),
        }
    }
}

fn strip_nextcloud(s: &str) -> &str {
    ["1|", "2|", "3|"]
        .into_iter()
        .find_map(|prefix| s.strip_prefix(prefix))
        .filter(|rest| rest.starts_with('$'))
        .unwrap_or(s)
}

fn is_ident(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_IDENT_LEN
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn split_crypt(s: &str) -> Option<(&str, &str)> {
    s.strip_prefix('$')
        .and_then(|rest| rest.split_once('$'))
        .filter(|(ident, _)| is_ident(ident))
}

impl CryptCheck {
    fn of(ident: &str) -> Option<&'static (HashScheme, CryptCheck)> {
        hashify::map!(ident.as_bytes(), (HashScheme, CryptCheck),
            "1" => (HashScheme::Md5Crypt, CryptCheck::Md5),
            "5" => (HashScheme::Sha256Crypt, CryptCheck::Sha256),
            "6" => (HashScheme::Sha512Crypt, CryptCheck::Sha512),
            "sha1" => (HashScheme::Sha1Crypt, CryptCheck::Sha1),
            "2a" => (HashScheme::Bcrypt, CryptCheck::Bcrypt),
            "2b" => (HashScheme::Bcrypt, CryptCheck::Bcrypt),
            "2y" => (HashScheme::Bcrypt, CryptCheck::Bcrypt),
            "argon2i" => (HashScheme::Argon2i, CryptCheck::Argon2),
            "argon2d" => (HashScheme::Argon2d, CryptCheck::Argon2),
            "argon2id" => (HashScheme::Argon2id, CryptCheck::Argon2),
            "pbkdf2-sha256" => (HashScheme::Pbkdf2Sha256, CryptCheck::Pbkdf2),
            "pbkdf2-sha512" => (HashScheme::Pbkdf2Sha512, CryptCheck::Pbkdf2),
            "scrypt" => (HashScheme::Scrypt, CryptCheck::Scrypt),
            "y" => (HashScheme::Yescrypt, CryptCheck::Refused),
            "gy" => (HashScheme::GostYescrypt, CryptCheck::Refused),
            "7" => (HashScheme::LibsodiumScrypt, CryptCheck::Refused),
            "bcrypt-sha256" => (HashScheme::BcryptSha256, CryptCheck::Refused),
            "2x" => (HashScheme::Bcrypt2x, CryptCheck::Refused),
            "apr1" => (HashScheme::Apr1, CryptCheck::Refused),
            "md5" => (HashScheme::SunMd5, CryptCheck::Refused),
            "3" => (HashScheme::NtHash, CryptCheck::Refused),
            "pbkdf2" => (HashScheme::Pbkdf2Sha1, CryptCheck::Refused),
        )
    }
}

fn split_tag(s: &str) -> Option<(&str, &str)> {
    s.strip_prefix('{')
        .and_then(|rest| rest.split_once('}'))
        .filter(|(tag, _)| is_ident(tag))
}

impl Encoding {
    fn split(tag: &str) -> Option<(&str, Encoding)> {
        match tag.rsplit_once('.') {
            Some((name, suffix)) => hashify::map_ignore_case!(suffix.as_bytes(), Encoding,
                "HEX" => Encoding::Hex,
                "B64" => Encoding::Base64,
                "BASE64" => Encoding::Base64,
            )
            .map(|encoding| (name, *encoding)),
            None => Some((tag, Encoding::Default)),
        }
    }

    fn decode(self, body: &str) -> Option<Vec<u8>> {
        match self {
            Encoding::Hex => hex_decode(body),
            Encoding::Base64 | Encoding::Default => b64_decode(body),
        }
    }
}

impl Tag {
    fn of(name: &str) -> Option<&'static (HashScheme, Tag)> {
        hashify::map_ignore_case!(name.as_bytes(), (HashScheme, Tag),
            "SHA512-CRYPT" => (HashScheme::Sha512Crypt, Tag::CryptFamily("$6$")),
            "SHA256-CRYPT" => (HashScheme::Sha256Crypt, Tag::CryptFamily("$5$")),
            "MD5-CRYPT" => (HashScheme::Md5Crypt, Tag::CryptFamily("$1$")),
            "BLF-CRYPT" => (HashScheme::Bcrypt, Tag::CryptFamily("$2")),
            "ARGON2I" => (HashScheme::Argon2i, Tag::CryptFamily("$argon2i$")),
            "ARGON2ID" => (HashScheme::Argon2id, Tag::CryptFamily("$argon2id$")),
            "ARGON2" => (HashScheme::Argon2, Tag::CryptFamily("$argon2")),
            "SCRYPT" => (HashScheme::Scrypt, Tag::CryptFamily("$scrypt$")),
            "PBKDF2" => (HashScheme::DovecotPbkdf2, Tag::Pbkdf2),
            "CRYPT" => (HashScheme::Crypt, Tag::Crypt),
            "MD5" => (HashScheme::Md5, Tag::Md5),
            "LDAP-MD5" => (HashScheme::Md5, Tag::Digest("MD5", Digest::Exact(16), Encoding::Base64)),
            "PLAIN-MD5" => (HashScheme::Md5, Tag::Digest("MD5", Digest::Exact(16), Encoding::Hex)),
            "SHA" => (HashScheme::Sha, Tag::Digest("SHA", Digest::Exact(20), Encoding::Base64)),
            "SHA1" => (HashScheme::Sha, Tag::Digest("SHA", Digest::Exact(20), Encoding::Base64)),
            "SHA256" => (HashScheme::Sha256, Tag::Digest("SHA256", Digest::Exact(32), Encoding::Base64)),
            "SHA512" => (HashScheme::Sha512, Tag::Digest("SHA512", Digest::Exact(64), Encoding::Base64)),
            "SSHA" => (HashScheme::Ssha, Tag::Digest("SSHA", Digest::Salted(20), Encoding::Base64)),
            "SSHA256" => (HashScheme::Ssha256, Tag::Digest("SSHA256", Digest::Salted(32), Encoding::Base64)),
            "SSHA512" => (HashScheme::Ssha512, Tag::Digest("SSHA512", Digest::Salted(64), Encoding::Base64)),
            "PLAIN" => (HashScheme::Plain, Tag::Plain),
            "CLEAR" => (HashScheme::Plain, Tag::Plain),
            "CLEARTEXT" => (HashScheme::Plain, Tag::Plain),
            "SMD5" => (HashScheme::Smd5, Tag::Refused),
            "SHA384" => (HashScheme::Sha384, Tag::Refused),
            "SSHA384" => (HashScheme::Ssha384, Tag::Refused),
            "NTLM" => (HashScheme::Ntlm, Tag::Refused),
            "LANMAN" => (HashScheme::Lanman, Tag::Refused),
            "MD4" => (HashScheme::Md4, Tag::Refused),
            "PLAIN-MD4" => (HashScheme::Md4, Tag::Refused),
            "DIGEST-MD5" => (HashScheme::DigestMd5, Tag::Refused),
            "CRAM-MD5" => (HashScheme::CramMd5, Tag::Refused),
            "SCRAM-SHA-1" => (HashScheme::ScramSha1, Tag::Refused),
            "SCRAM-SHA-256" => (HashScheme::ScramSha256, Tag::Refused),
            "OTP" => (HashScheme::Otp, Tag::Refused),
            "SKEY" => (HashScheme::Skey, Tag::Refused),
            "RPA" => (HashScheme::Rpa, Tag::Refused),
        )
    }
}

impl SourceCredential {
    fn tagged(s: &str) -> Result<SourceCredential, HashRefusal> {
        let Some((tag, body)) = split_tag(s) else {
            return Err(HashRefusal::Unrecognised);
        };
        let unknown = || HashRefusal::Unsupported(HashScheme::Unknown);
        let (name, encoding) = Encoding::split(tag).ok_or_else(unknown)?;
        let &(scheme, kind) = Tag::of(name).ok_or_else(unknown)?;
        match (kind, encoding) {
            (Tag::CryptFamily(prefix), Encoding::Default) => {
                SourceCredential::crypt_family(scheme, body, prefix)
            }
            (Tag::Pbkdf2, Encoding::Default) if body.starts_with("$pbkdf2") => {
                StalwartSecret::crypt(body).map(SourceCredential::Hash)
            }
            (Tag::Crypt, Encoding::Default) => SourceCredential::crypt_body(body),
            (Tag::Md5, Encoding::Default) if body.starts_with("$1$") => {
                StalwartSecret::crypt(body).map(SourceCredential::Hash)
            }
            (Tag::Md5, _) => {
                Digest::Exact(16).secret(scheme, "MD5", body, encoding, Encoding::Base64)
            }
            (Tag::Digest(name, kind, default), _) => {
                kind.secret(scheme, name, body, encoding, default)
            }
            (Tag::Plain, _) => {
                ClearPassword::decode(body, encoding).map(SourceCredential::Cleartext)
            }
            (Tag::CryptFamily(_) | Tag::Pbkdf2 | Tag::Crypt | Tag::Refused, _) => {
                Err(HashRefusal::Unsupported(scheme))
            }
        }
    }

    fn crypt_family(
        scheme: HashScheme,
        body: &str,
        prefix: &str,
    ) -> Result<SourceCredential, HashRefusal> {
        if body.starts_with(prefix) {
            return StalwartSecret::crypt(body).map(SourceCredential::Hash);
        }
        match StalwartSecret::crypt(body) {
            Err(HashRefusal::Unsupported(other)) if other != HashScheme::Unknown => {
                Err(HashRefusal::Unsupported(other))
            }
            _ => Err(HashRefusal::Malformed(scheme)),
        }
    }

    fn crypt_body(body: &str) -> Result<SourceCredential, HashRefusal> {
        match body.as_bytes().first() {
            Some(b'$') => StalwartSecret::crypt(body).map(SourceCredential::Hash),
            _ if is_bsdi_crypt(body) => Err(HashRefusal::Unsupported(HashScheme::BsdiCrypt)),
            _ if is_des_crypt(body) => StalwartSecret::des(body).map(SourceCredential::Hash),
            _ => Err(HashRefusal::Malformed(HashScheme::Crypt)),
        }
    }
}

impl Digest {
    fn secret(
        self,
        scheme: HashScheme,
        name: &str,
        body: &str,
        encoding: Encoding,
        default: Encoding,
    ) -> Result<SourceCredential, HashRefusal> {
        let hex_shaped = match self {
            Digest::Exact(len) => body.len() == len * 2,
            Digest::Salted(len) => body.len() > len * 2 && body.len().is_multiple_of(2),
        } && body.bytes().all(|b| b.is_ascii_hexdigit());
        let encoding = match encoding {
            Encoding::Default if hex_shaped => Encoding::Hex,
            Encoding::Default => default,
            explicit => explicit,
        };
        let bytes = encoding
            .decode(body)
            .ok_or(HashRefusal::Malformed(scheme))?;
        let fits = match self {
            Digest::Exact(len) => bytes.len() == len,
            Digest::Salted(len) => bytes.len() > len,
        };
        if !fits {
            return Err(HashRefusal::Malformed(scheme));
        }
        let mut out = String::with_capacity(name.len() + 2 + STANDARD.encoded_len(bytes.len()));
        out.push('{');
        out.push_str(name);
        out.push('}');
        STANDARD.encode_append(&bytes, &mut out);
        StalwartSecret::checked(out).map(SourceCredential::Hash)
    }
}

fn hex_decode(body: &str) -> Option<Vec<u8>> {
    let (pairs, rest) = body.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[high, low]| decode_pair(high, low))
        .collect()
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/stalwart/src/secret/tests.rs"]
mod tests;
