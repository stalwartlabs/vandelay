/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs LLC <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::time::Duration;

use serde_json::Value;
use ureq::Body;
use ureq::http::Response;

use crate::logging::Logger;
use crate::net::encode::FormBody;
use crate::net::http::{AgentProfile, ClientOptions, HttpCore, Methods, Redirects};
use crate::net::retry::RetryAfter;
use crate::sync::cancel::Cancel;

const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded";
const MAX_TOKEN_BODY: u64 = 10 * 1024 * 1024;
const PROFILE: AgentProfile = AgentProfile {
    redirects: Redirects::Follow,
    methods: Methods::Standard,
    max_body: MAX_TOKEN_BODY,
};

pub struct TokenEndpoint {
    core: HttpCore,
}

impl TokenEndpoint {
    pub fn new(options: ClientOptions) -> TokenEndpoint {
        TokenEndpoint {
            core: HttpCore::new(options.ungated(), PROFILE),
        }
    }

    pub fn logger(&self) -> &Logger {
        self.core.logger()
    }

    pub fn cancel(&self) -> &Cancel {
        self.core.cancel()
    }

    pub fn post(&self, url: &str, form: &FormBody) -> Result<Response<Body>, ureq::Error> {
        self.core
            .agent()
            .post(url)
            .header("Content-Type", FORM_CONTENT_TYPE)
            .send(form.as_str().as_bytes())
    }

    pub fn read_json(&self, resp: &mut Response<Body>) -> Result<Value, ureq::Error> {
        resp.body_mut()
            .with_config()
            .limit(self.core.max_body())
            .read_json()
    }

    pub fn retry_after(resp: &Response<Body>) -> Option<Duration> {
        RetryAfter::parse_now(resp.headers().get("Retry-After")?.to_str().ok()?)
    }

    pub fn json(&self, resp: &mut Response<Body>) -> Value {
        self.read_json(resp).unwrap_or(Value::Null)
    }
}
