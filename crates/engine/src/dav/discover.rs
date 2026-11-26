/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use url::Url;

use crate::dav::client::{DavClient, MultiStatus};
use crate::dav::error::DavError;
use crate::dav::href::{Href, HrefError};
use crate::dav::parse::ResourceProps;
use crate::dav::retry::DavOutcome;
use crate::dav::xml::Propfind;
use crate::net::http::LoggedUrl;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DavKind {
    Caldav,
    Carddav,
    Webdav,
}

impl DavKind {
    pub fn well_known_uri(self) -> Option<&'static str> {
        match self {
            DavKind::Caldav => Some("/.well-known/caldav"),
            DavKind::Carddav => Some("/.well-known/carddav"),
            DavKind::Webdav => None,
        }
    }

    pub fn home_set_body(self) -> Option<&'static str> {
        match self {
            DavKind::Caldav => Some(Propfind::CalendarHomeSet.body()),
            DavKind::Carddav => Some(Propfind::AddressbookHomeSet.body()),
            DavKind::Webdav => None,
        }
    }

    pub fn principal_and_home_set_body(self) -> Option<&'static str> {
        match self {
            DavKind::Caldav => Some(Propfind::PrincipalAndCalendarHomeSet.body()),
            DavKind::Carddav => Some(Propfind::PrincipalAndAddressbookHomeSet.body()),
            DavKind::Webdav => None,
        }
    }

    pub fn collection_listing_body(self) -> &'static str {
        match self {
            DavKind::Caldav => Propfind::CalendarCollections.body(),
            DavKind::Carddav => Propfind::AddressbookCollections.body(),
            DavKind::Webdav => Propfind::WebdavListing.body(),
        }
    }

    pub fn extract_home_set(self, props: &ResourceProps) -> Option<&str> {
        match self {
            DavKind::Caldav => props.calendar_home_set.as_deref(),
            DavKind::Carddav => props.addressbook_home_set.as_deref(),
            DavKind::Webdav => None,
        }
    }

    pub fn item_resourcetype_matches(self, props: &ResourceProps) -> bool {
        match self {
            DavKind::Caldav => props.is_calendar,
            DavKind::Carddav => props.is_addressbook,
            DavKind::Webdav => props.is_collection,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DiscoveredCollection {
    pub url: String,
    pub href: Href,
    pub props: ResourceProps,
}

#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error("transport: {0}")]
    Transport(#[from] DavError),
    #[error("href: {0}")]
    Href(#[from] HrefError),
    #[error("no DAV collections found under {}", LoggedUrl(url))]
    NotFound { url: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionListing {
    Complete,
    Fallback,
    Incomplete,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DavPrincipal {
    Discover,
    Fixed(String),
}

#[derive(Debug, Clone)]
pub struct ForeignCollection {
    pub href: Href,
    pub owner: Option<String>,
    pub mountpoint: bool,
}

#[derive(Debug, Clone)]
pub struct Discovery {
    pub principal_url: Option<String>,
    pub home_set_url: String,
    pub collections: Vec<DiscoveredCollection>,
    pub foreign: Vec<ForeignCollection>,
    pub listing: CollectionListing,
    pub refused: Option<String>,
}

struct Listed {
    collections: Vec<DiscoveredCollection>,
    complete: bool,
    gone: bool,
}

impl Discovery {
    pub fn run(
        client: &DavClient,
        kind: DavKind,
        user_url: &str,
    ) -> Result<Discovery, DiscoveryError> {
        let mut probe = Probe {
            client,
            kind,
            named: NamedUrl(Href::resolve(user_url, "")?),
            fallback: false,
            temporary: None,
            refused: None,
        };
        let found = probe.home_or_collection(user_url);
        if let Some(disc) = probe.pass_refusal(found)? {
            return Ok(disc);
        }
        probe.fallback = true;
        let found = probe.via_principal(user_url);
        if let Some(disc) = probe.pass_refusal(found)? {
            return Ok(disc);
        }
        if let Some(well_known) = kind.well_known_uri() {
            let absolute = Href::join_absolute(user_url, well_known)?;
            let found = probe.via_principal(&absolute);
            if let Some(disc) = probe.name_refusal(found)? {
                return Ok(disc);
            }
            let found = probe.home_or_collection(&absolute);
            if let Some(disc) = probe.name_refusal(found)? {
                return Ok(disc);
            }
        }
        Err(
            match probe.temporary.or(probe.refused.map(DavError::Refused)) {
                Some(error) => DiscoveryError::Transport(error),
                None => DiscoveryError::NotFound {
                    url: user_url.to_owned(),
                },
            },
        )
    }

    pub fn fixed(
        client: &DavClient,
        kind: DavKind,
        home_url: &str,
        principal_url: &str,
    ) -> Result<Discovery, DiscoveryError> {
        let probe = Probe {
            client,
            kind,
            named: NamedUrl(Href::resolve(home_url, "")?),
            fallback: false,
            temporary: None,
            refused: None,
        };
        let principal = Href::resolve(principal_url, "")?;
        let listed = probe.collections(home_url)?;
        if listed.gone {
            return Err(DiscoveryError::NotFound {
                url: home_url.to_owned(),
            });
        }
        let mut collections = Vec::with_capacity(listed.collections.len());
        let mut foreign = Vec::new();
        let mut complete = listed.complete;
        for collection in listed.collections {
            let owner = collection
                .props
                .owner
                .as_deref()
                .map(|owner| Href::resolve(&collection.url, owner))
                .transpose()?;
            if !collection.props.is_mountpoint
                && owner
                    .as_ref()
                    .is_some_and(|owner| Discovery::same_principal(owner, &principal))
            {
                collections.push(collection);
            } else {
                complete &= owner.is_some();
                foreign.push(ForeignCollection {
                    href: collection.href,
                    owner: collection.props.owner,
                    mountpoint: collection.props.is_mountpoint,
                });
            }
        }
        Ok(Discovery {
            principal_url: Some(principal.into()),
            home_set_url: home_url.to_owned(),
            collections,
            foreign,
            listing: if complete {
                CollectionListing::Complete
            } else {
                CollectionListing::Incomplete
            },
            refused: None,
        })
    }

    fn same_principal(owner: &Url, principal: &Url) -> bool {
        owner.scheme() == principal.scheme()
            && owner.host_str() == principal.host_str()
            && owner.port_or_known_default() == principal.port_or_known_default()
            && Href::from_url(owner).as_str().trim_end_matches('/')
                == Href::from_url(principal).as_str().trim_end_matches('/')
    }
}

struct NamedUrl(Url);

impl NamedUrl {
    fn covers(&self, url: &Url) -> bool {
        let named = &self.0;
        if named.host_str() != url.host_str() {
            return false;
        }
        let same_port = named.port_or_known_default() == url.port_or_known_default();
        if named.scheme() == url.scheme() {
            return same_port;
        }
        named.scheme() == "http"
            && url.scheme() == "https"
            && (same_port || (named.port().is_none() && url.port().is_none()))
    }

    fn check(&self, url: &str) -> Result<(), DavError> {
        if Url::parse(url).is_ok_and(|url| self.covers(&url)) {
            return Ok(());
        }
        Err(DavError::Refused(format!(
            "{}: outside --url {}",
            LoggedUrl(url),
            LoggedUrl(self.0.as_str())
        )))
    }
}

struct Probe<'a> {
    client: &'a DavClient,
    kind: DavKind,
    named: NamedUrl,
    fallback: bool,
    temporary: Option<DavError>,
    refused: Option<String>,
}

impl Probe<'_> {
    fn pass_dead_end(&mut self, err: DavError) -> Result<(), DiscoveryError> {
        if !err.is_dead_end() {
            return Err(DiscoveryError::Transport(err));
        }
        if self.temporary.is_none() && err.is_temporary() {
            self.temporary = Some(err);
        }
        Ok(())
    }

    fn pass_refusal(
        &mut self,
        found: Result<Option<Discovery>, DiscoveryError>,
    ) -> Result<Option<Discovery>, DiscoveryError> {
        match found {
            Err(DiscoveryError::Transport(DavError::Refused(refused))) => {
                self.refused.get_or_insert(refused);
                Ok(None)
            }
            found => found,
        }
    }

    fn name_refusal(
        &self,
        found: Result<Option<Discovery>, DiscoveryError>,
    ) -> Result<Option<Discovery>, DiscoveryError> {
        match (found, &self.refused) {
            (Err(DiscoveryError::Transport(DavError::Auth(rejected))), Some(refused)) => {
                let refusal = DavError::Refused(refused.clone());
                Err(DavError::Auth(format!("{rejected}; {refusal}")).into())
            }
            (found, _) => found,
        }
    }

    fn propfind(&mut self, url: &str, body: &str) -> Result<Option<MultiStatus>, DiscoveryError> {
        self.named.check(url)?;
        match self.client.propfind_responses(url, 0, body, url) {
            Ok(ms) => Ok(Some(ms)),
            Err(e) => self.pass_dead_end(e).map(|()| None),
        }
    }

    fn home_or_collection(&mut self, url: &str) -> Result<Option<Discovery>, DiscoveryError> {
        let listed = match self.collections(url) {
            Ok(listed) => listed,
            Err(DiscoveryError::Transport(e)) => return self.pass_dead_end(e).map(|()| None),
            Err(e) => return Err(e),
        };
        if listed.collections.is_empty() {
            return Ok(None);
        }
        let principal_url = self.principal_url(url)?;
        Ok(Some(self.found(principal_url, url.to_owned(), listed)))
    }

    fn found(
        &mut self,
        principal_url: Option<String>,
        home_set_url: String,
        listed: Listed,
    ) -> Discovery {
        let listing = match (listed.complete, self.fallback) {
            (false, _) => CollectionListing::Incomplete,
            (true, true) => CollectionListing::Fallback,
            (true, false) => CollectionListing::Complete,
        };
        Discovery {
            principal_url,
            home_set_url,
            collections: listed.collections,
            foreign: Vec::new(),
            listing,
            refused: self.refused.take(),
        }
    }

    fn principal_url(&mut self, url: &str) -> Result<Option<String>, DiscoveryError> {
        if self.kind == DavKind::Webdav {
            return Ok(None);
        }
        let Some(ms) = self.propfind(url, Propfind::CurrentUserPrincipal.body())? else {
            return Ok(None);
        };
        let Some(principal_href) = ms
            .responses
            .iter()
            .find_map(|r| r.props.current_user_principal.as_deref())
        else {
            return Ok(None);
        };
        let resolved = Href::parse(&ms.final_url, principal_href)?.to_absolute(&ms.final_url)?;
        Ok(Some(resolved))
    }

    fn via_principal(&mut self, url: &str) -> Result<Option<Discovery>, DiscoveryError> {
        let kind = self.kind;
        let Some(combined_body) = kind.principal_and_home_set_body() else {
            return Ok(None);
        };
        let Some(first_ms) = self.propfind(url, combined_body)? else {
            return Ok(None);
        };
        let first_final_url = first_ms.final_url.as_str();
        let direct_home_set = first_ms
            .responses
            .iter()
            .find_map(|r| kind.extract_home_set(&r.props));
        let (principal_url, home_set_url) = if let Some(home) = direct_home_set {
            let resolved = Href::parse(first_final_url, home)?.to_absolute(first_final_url)?;
            (first_final_url.to_owned(), resolved)
        } else {
            let principal_href = first_ms
                .responses
                .iter()
                .find_map(|r| r.props.current_user_principal.as_deref());
            let principal_url = match principal_href {
                Some(rel) => Href::parse(first_final_url, rel)?.to_absolute(first_final_url)?,
                None => first_final_url.to_owned(),
            };
            let Some(home_set_body) = kind.home_set_body() else {
                return Ok(None);
            };
            let Some(home_ms) = self.propfind(&principal_url, home_set_body)? else {
                return Ok(None);
            };
            let principal_after_redirect = home_ms.final_url.as_str();
            let Some(home_set_rel) = home_ms
                .responses
                .iter()
                .find_map(|r| kind.extract_home_set(&r.props))
            else {
                return Ok(None);
            };
            let resolved = Href::parse(principal_after_redirect, home_set_rel)?
                .to_absolute(principal_after_redirect)?;
            (principal_url, resolved)
        };
        let listed = self.collections(&home_set_url)?;
        Ok(Some(self.found(Some(principal_url), home_set_url, listed)))
    }

    fn collections(&self, url: &str) -> Result<Listed, DiscoveryError> {
        let kind = self.kind;
        self.named.check(url)?;
        let ms = self
            .client
            .propfind_responses(url, 1, kind.collection_listing_body(), url)?;
        if !DavOutcome::is_error(ms.status) && ms.responses.is_empty() {
            return Err(DavError::Incomplete(format!(
                "{} answered no response, not even for itself",
                LoggedUrl(url)
            ))
            .into());
        }
        let mut complete = !ms.without_credentials();
        if !complete {
            self.client.logger().warn(format_args!(
                "{} was listed without credentials after a redirect",
                LoggedUrl(url)
            ));
        }
        let gone = DavOutcome::is_gone(ms.status);
        let self_href = Href::parse(url, "").map(Href::into_string).ok();
        let mut out: Vec<DiscoveredCollection> = Vec::new();
        for r in ms.responses {
            match r.status.filter(|s| !(200..300).contains(s)) {
                Some(status) if DavOutcome::is_gone(status) => continue,
                Some(status) => {
                    self.client.logger().warn(format_args!(
                        "{} answered HTTP {status} in the listing of {}",
                        r.href.as_str(),
                        LoggedUrl(url)
                    ));
                    complete = false;
                    continue;
                }
                None if !r.props.resourcetype_read => {
                    self.client.logger().warn(format_args!(
                        "{} has no readable resourcetype in the listing of {}",
                        r.href.as_str(),
                        LoggedUrl(url)
                    ));
                    complete = false;
                    continue;
                }
                None => {}
            }
            if kind == DavKind::Webdav {
                let is_self = self_href.as_deref() == Some(r.href.as_str());
                if !r.props.is_collection || !is_self {
                    continue;
                }
            } else {
                if !kind.item_resourcetype_matches(&r.props) {
                    continue;
                }
                if r.props.supports_only_vfreebusy() {
                    self.client.logger().warn(format_args!(
                        "calendar {} supports only VFREEBUSY; skipped",
                        r.href.as_str(),
                    ));
                    continue;
                }
            }
            out.push(DiscoveredCollection {
                url: r.href.to_absolute(url)?,
                href: r.href,
                props: r.props,
            });
        }
        Ok(Listed {
            collections: out,
            complete,
            gone,
        })
    }
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/dav/discover/tests.rs"]
mod tests;
