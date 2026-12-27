/*
 * SPDX-FileCopyrightText: 2020 Stalwart Labs <hello@stalw.art>
 *
 * SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-SEL
 */

use std::str::FromStr;

use calcard::common::timezone::Tz;

const MICROSOFT_TZONE: &str = "tzone://Microsoft/";
const MICROSOFT_UTC: &str = "Utc";
const UTC: &str = "Etc/UTC";

type Iana = &'static str;

macro_rules! windows_zones {
    ($($windows:literal => $iana:literal,)+) => {
        #[cfg(all(test, vandelay_tests))]
        const WINDOWS_NAMES: &[&str] = &[$($windows,)+];

        pub(crate) const WINDOWS_ZONES: &[&str] = &[$($iana,)+];

        impl ZoneId<'_> {
            pub fn windows_iana(self) -> Option<&'static str> {
                hashify::map_ignore_case!(
                    self.0.trim().as_bytes(),
                    Iana,
                    $($windows => $iana,)+
                )
                .copied()
            }
        }
    };
}

#[derive(Debug, Clone, Copy)]
pub struct ZoneId<'a>(pub &'a str);

impl ZoneId<'_> {
    pub fn iana(self) -> Option<String> {
        let key = self.0.trim();
        if key.is_empty() {
            return None;
        }
        if let Some(rest) = key.strip_prefix(MICROSOFT_TZONE) {
            return rest
                .eq_ignore_ascii_case(MICROSOFT_UTC)
                .then(|| UTC.to_owned());
        }
        if let Some(iana) = self.windows_iana() {
            return Some(iana.to_owned());
        }
        Tz::from_str(key)
            .ok()
            .and_then(|tz| tz.name().map(|name| name.into_owned()))
    }
}

windows_zones! {
    "UTC" => "Etc/UTC",
    "Coordinated Universal Time" => "Etc/UTC",
    "UTC-11" => "Etc/GMT+11",
    "UTC-09" => "Etc/GMT+9",
    "UTC-08" => "Etc/GMT+8",
    "UTC-02" => "Etc/GMT+2",
    "UTC+12" => "Etc/GMT-12",
    "UTC+13" => "Etc/GMT-13",
    "Dateline Standard Time" => "Etc/GMT+12",
    "Aleutian Standard Time" => "America/Adak",
    "Hawaiian Standard Time" => "Pacific/Honolulu",
    "Marquesas Standard Time" => "Pacific/Marquesas",
    "Alaskan Standard Time" => "America/Anchorage",
    "Pacific Standard Time (Mexico)" => "America/Tijuana",
    "Pacific Standard Time" => "America/Los_Angeles",
    "US Mountain Standard Time" => "America/Phoenix",
    "Mountain Standard Time (Mexico)" => "America/Mazatlan",
    "Mountain Standard Time" => "America/Denver",
    "Yukon Standard Time" => "America/Whitehorse",
    "Central America Standard Time" => "America/Guatemala",
    "Central Standard Time" => "America/Chicago",
    "Easter Island Standard Time" => "Pacific/Easter",
    "Central Standard Time (Mexico)" => "America/Mexico_City",
    "Canada Central Standard Time" => "America/Regina",
    "SA Pacific Standard Time" => "America/Bogota",
    "Eastern Standard Time (Mexico)" => "America/Cancun",
    "Eastern Standard Time" => "America/New_York",
    "Haiti Standard Time" => "America/Port-au-Prince",
    "Cuba Standard Time" => "America/Havana",
    "US Eastern Standard Time" => "America/Indianapolis",
    "Turks And Caicos Standard Time" => "America/Grand_Turk",
    "Paraguay Standard Time" => "America/Asuncion",
    "Atlantic Standard Time" => "America/Halifax",
    "Venezuela Standard Time" => "America/Caracas",
    "Central Brazilian Standard Time" => "America/Cuiaba",
    "SA Western Standard Time" => "America/La_Paz",
    "Pacific SA Standard Time" => "America/Santiago",
    "Newfoundland Standard Time" => "America/St_Johns",
    "Tocantins Standard Time" => "America/Araguaina",
    "E. South America Standard Time" => "America/Sao_Paulo",
    "SA Eastern Standard Time" => "America/Cayenne",
    "Argentina Standard Time" => "America/Argentina/Buenos_Aires",
    "Greenland Standard Time" => "America/Godthab",
    "Montevideo Standard Time" => "America/Montevideo",
    "Magallanes Standard Time" => "America/Punta_Arenas",
    "Saint Pierre Standard Time" => "America/Miquelon",
    "Bahia Standard Time" => "America/Bahia",
    "Mid-Atlantic Standard Time" => "Atlantic/South_Georgia",
    "Azores Standard Time" => "Atlantic/Azores",
    "Cape Verde Standard Time" => "Atlantic/Cape_Verde",
    "GMT Standard Time" => "Europe/London",
    "Greenwich Standard Time" => "Atlantic/Reykjavik",
    "Sao Tome Standard Time" => "Africa/Sao_Tome",
    "Morocco Standard Time" => "Africa/Casablanca",
    "W. Europe Standard Time" => "Europe/Berlin",
    "Central Europe Standard Time" => "Europe/Budapest",
    "Romance Standard Time" => "Europe/Paris",
    "Central European Standard Time" => "Europe/Warsaw",
    "W. Central Africa Standard Time" => "Africa/Lagos",
    "Jordan Standard Time" => "Asia/Amman",
    "GTB Standard Time" => "Europe/Bucharest",
    "Middle East Standard Time" => "Asia/Beirut",
    "Egypt Standard Time" => "Africa/Cairo",
    "E. Europe Standard Time" => "Europe/Chisinau",
    "Syria Standard Time" => "Asia/Damascus",
    "West Bank Standard Time" => "Asia/Hebron",
    "South Africa Standard Time" => "Africa/Johannesburg",
    "FLE Standard Time" => "Europe/Kiev",
    "Israel Standard Time" => "Asia/Jerusalem",
    "South Sudan Standard Time" => "Africa/Juba",
    "Kaliningrad Standard Time" => "Europe/Kaliningrad",
    "Sudan Standard Time" => "Africa/Khartoum",
    "Libya Standard Time" => "Africa/Tripoli",
    "Namibia Standard Time" => "Africa/Windhoek",
    "Arabic Standard Time" => "Asia/Baghdad",
    "Turkey Standard Time" => "Europe/Istanbul",
    "Arab Standard Time" => "Asia/Riyadh",
    "Belarus Standard Time" => "Europe/Minsk",
    "Russian Standard Time" => "Europe/Moscow",
    "E. Africa Standard Time" => "Africa/Nairobi",
    "Iran Standard Time" => "Asia/Tehran",
    "Arabian Standard Time" => "Asia/Dubai",
    "Astrakhan Standard Time" => "Europe/Astrakhan",
    "Azerbaijan Standard Time" => "Asia/Baku",
    "Russia Time Zone 3" => "Europe/Samara",
    "Mauritius Standard Time" => "Indian/Mauritius",
    "Saratov Standard Time" => "Europe/Saratov",
    "Georgian Standard Time" => "Asia/Tbilisi",
    "Volgograd Standard Time" => "Europe/Volgograd",
    "Caucasus Standard Time" => "Asia/Yerevan",
    "Afghanistan Standard Time" => "Asia/Kabul",
    "West Asia Standard Time" => "Asia/Tashkent",
    "Ekaterinburg Standard Time" => "Asia/Yekaterinburg",
    "Pakistan Standard Time" => "Asia/Karachi",
    "Qyzylorda Standard Time" => "Asia/Qyzylorda",
    "India Standard Time" => "Asia/Kolkata",
    "Sri Lanka Standard Time" => "Asia/Colombo",
    "Nepal Standard Time" => "Asia/Katmandu",
    "Central Asia Standard Time" => "Asia/Almaty",
    "Bangladesh Standard Time" => "Asia/Dhaka",
    "Omsk Standard Time" => "Asia/Omsk",
    "Myanmar Standard Time" => "Asia/Rangoon",
    "SE Asia Standard Time" => "Asia/Bangkok",
    "Altai Standard Time" => "Asia/Barnaul",
    "W. Mongolia Standard Time" => "Asia/Hovd",
    "North Asia Standard Time" => "Asia/Krasnoyarsk",
    "N. Central Asia Standard Time" => "Asia/Novosibirsk",
    "Tomsk Standard Time" => "Asia/Tomsk",
    "China Standard Time" => "Asia/Shanghai",
    "North Asia East Standard Time" => "Asia/Irkutsk",
    "Singapore Standard Time" => "Asia/Singapore",
    "W. Australia Standard Time" => "Australia/Perth",
    "Taipei Standard Time" => "Asia/Taipei",
    "Ulaanbaatar Standard Time" => "Asia/Ulaanbaatar",
    "Aus Central W. Standard Time" => "Australia/Eucla",
    "Transbaikal Standard Time" => "Asia/Chita",
    "Tokyo Standard Time" => "Asia/Tokyo",
    "North Korea Standard Time" => "Asia/Pyongyang",
    "Korea Standard Time" => "Asia/Seoul",
    "Yakutsk Standard Time" => "Asia/Yakutsk",
    "Cen. Australia Standard Time" => "Australia/Adelaide",
    "AUS Central Standard Time" => "Australia/Darwin",
    "E. Australia Standard Time" => "Australia/Brisbane",
    "AUS Eastern Standard Time" => "Australia/Sydney",
    "West Pacific Standard Time" => "Pacific/Port_Moresby",
    "Tasmania Standard Time" => "Australia/Hobart",
    "Vladivostok Standard Time" => "Asia/Vladivostok",
    "Lord Howe Standard Time" => "Australia/Lord_Howe",
    "Bougainville Standard Time" => "Pacific/Bougainville",
    "Russia Time Zone 10" => "Asia/Srednekolymsk",
    "Magadan Standard Time" => "Asia/Magadan",
    "Norfolk Standard Time" => "Pacific/Norfolk",
    "Sakhalin Standard Time" => "Asia/Sakhalin",
    "Central Pacific Standard Time" => "Pacific/Guadalcanal",
    "Russia Time Zone 11" => "Asia/Kamchatka",
    "New Zealand Standard Time" => "Pacific/Auckland",
    "Fiji Standard Time" => "Pacific/Fiji",
    "Kamchatka Standard Time" => "Asia/Kamchatka",
    "Chatham Islands Standard Time" => "Pacific/Chatham",
    "Tonga Standard Time" => "Pacific/Tongatapu",
    "Samoa Standard Time" => "Pacific/Apia",
    "Line Islands Standard Time" => "Pacific/Kiritimati",
}

#[cfg(all(test, vandelay_tests))]
#[rustfmt::skip]
#[path = "../../../../../vandelay-tests/unit/engine/src/exchange/tz/tests.rs"]
mod tests;
