/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

const PREFIX: &str = "/assets/";
const HASH_BYTES: usize = 8;

const CSS: &str = "text/css; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";
const WOFF2: &str = "font/woff2";
const TEXT: &str = "text/plain; charset=utf-8";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Asset {
    pub path: &'static str,
    pub media: &'static str,
    pub body: &'static [u8],
}

macro_rules! assets {
    ($($id:ident => $path:literal, $media:expr;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum AssetId {
            $($id),+
        }

        impl AssetId {
            pub const ALL: &'static [AssetId] = &[$(AssetId::$id),+];

            pub const fn asset(self) -> &'static Asset {
                match self {
                    $(AssetId::$id => &Asset {
                        path: $path,
                        media: $media,
                        body: include_bytes!(concat!("../assets/", $path)),
                    }),+
                }
            }

            pub fn by_path(path: &[u8]) -> Option<AssetId> {
                hashify::map!(path, AssetId, $($path => AssetId::$id),+).copied()
            }
        }
    };
}

assets! {
    Css => "vandelay.css", CSS;
    App => "app.js", JS;
    Htmx => "htmx.min.js", JS;
    Sse => "sse.js", JS;
    Inter => "fonts/inter-latin-wght-normal.woff2", WOFF2;
    Jakarta => "fonts/plus-jakarta-sans-latin-wght-normal.woff2", WOFF2;
    Mono400 => "fonts/jetbrains-mono-latin-400-normal.woff2", WOFF2;
    InterLicence => "fonts/inter-OFL.txt", TEXT;
    JakartaLicence => "fonts/plus-jakarta-sans-OFL.txt", TEXT;
    MonoLicence => "fonts/jetbrains-mono-OFL.txt", TEXT;
    LucideLicence => "icons/lucide-LICENSE.txt", TEXT;
}

#[derive(Debug, Clone)]
pub struct Assets {
    version: Box<str>,
}

impl Default for Assets {
    fn default() -> Assets {
        Assets::new()
    }
}

impl Assets {
    pub fn new() -> Assets {
        let mut hasher = blake3::Hasher::new();
        for asset in AssetId::ALL.iter().map(|id| id.asset()) {
            hasher.update(asset.path.as_bytes());
            hasher.update(&[0]);
            hasher.update(&(asset.body.len() as u64).to_le_bytes());
            hasher.update(asset.body);
        }
        let hex = hasher.finalize().to_hex();
        Assets {
            version: Box::from(hex.get(..HASH_BYTES * 2).unwrap_or(&hex)),
        }
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    pub fn url(&self, id: AssetId) -> String {
        let path = id.asset().path;
        let mut url = String::with_capacity(PREFIX.len() + self.version.len() + 1 + path.len());
        url.push_str(PREFIX);
        url.push_str(&self.version);
        url.push('/');
        url.push_str(path);
        url
    }

    pub fn get(&self, version: &str, path: &str) -> Option<&'static Asset> {
        if version != &*self.version {
            return None;
        }
        AssetId::by_path(path.as_bytes()).map(AssetId::asset)
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../vandelay-tests/unit/web/src/assets/tests.rs"]
mod tests;
