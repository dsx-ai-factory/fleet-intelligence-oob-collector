// Copyright (c) 2026, NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Removes secrets and network details from what a diagnostics report
//! carries. Hardware identifiers such as serial numbers, UUIDs, and MAC
//! addresses stay: inventory uploads them already, and diagnosis needs them.

use std::iter;
use std::net::{IpAddr, SocketAddr};

use serde_json::Value;

/// What a removed value reads as.
pub(crate) const REDACTED: &str = "[REDACTED]";

/// Parts of property names, compared case-insensitively, whose text values
/// are secrets wherever they appear: account and LDAP passwords, session
/// tokens, SNMP community strings, keys.
const SECRET_NAME_PARTS: &[&str] = &[
    "password",
    "passphrase",
    "secret",
    "token",
    "privatekey",
    "community",
    "cookie",
    "apikey",
];

/// Property names, compared case-insensitively, whose text values are
/// secrets or describe the customer's network.
const HIDDEN_NAMES: &[&str] = &[
    "authorization",
    "httpheaders",
    "address",
    "ipaddress",
    "ipv4addresses",
    "ipv4staticaddresses",
    "ipv6addresses",
    "ipv6staticaddresses",
    "ipv6defaultgateway",
    "ipv6staticdefaultgateways",
    "gateway",
    "subnetmask",
    "nameservers",
    "staticnameservers",
    "ntpservers",
    "serveraddress",
    "serveraddresses",
    "hostname",
    "fqdn",
    "domainname",
    "destination",
    "postaladdress",
];

/// Removes secrets and network details from `value`: every text value under
/// a property that holds them, and IP addresses, email addresses, private
/// keys, and bearer tokens inside any other text. Text under a property whose name contains
/// `version` keeps dotted numbers, which firmware versions share with IPv4
/// addresses. Booleans and numbers stay, so `PasswordChangeRequired` keeps
/// its meaning.
pub(crate) fn redact(value: &mut Value) {
    redact_under(None, value);
}

fn redact_under(name: Option<&str>, value: &mut Value) {
    match value {
        Value::String(text) => match name {
            Some(name) if hides(name) => REDACTED.clone_into(text),
            Some(name) if name.to_ascii_lowercase().contains("version") => {}
            _ => *text = redact_text(text),
        },
        Value::Array(items) => {
            for item in items {
                redact_under(name, item);
            }
        }
        Value::Object(fields) => {
            let hidden = name.filter(|name| hides(name));
            for (key, field) in fields.iter_mut() {
                redact_under(hidden.or(Some(key)), field);
            }
        }
        _ => {}
    }
}

fn hides(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    HIDDEN_NAMES.contains(&name.as_str())
        || SECRET_NAME_PARTS.iter().any(|part| name.contains(part))
}

/// `text` without IP addresses, email addresses, private keys, or bearer
/// tokens.
pub(crate) fn redact_text(text: &str) -> String {
    if text.contains("PRIVATE KEY") {
        return REDACTED.into();
    }
    let mut output = String::with_capacity(text.len());
    let mut token = String::new();
    let mut after_scheme = false;
    for character in text.chars().chain(iter::once('\n')) {
        if is_delimiter(character) {
            if !token.is_empty() {
                // A sentence can end right after an address.
                let core = token.trim_end_matches('.');
                let hidden = after_scheme || is_ip(core) || is_email(core) || is_web_token(core);
                after_scheme = !hidden && is_auth_scheme(core);
                if hidden {
                    output.push_str(REDACTED);
                    output.push_str(&token[core.len()..]);
                } else {
                    output.push_str(&token);
                }
                token.clear();
            }
            output.push(character);
        } else {
            token.push(character);
        }
    }
    output.pop();
    output
}

fn is_delimiter(character: char) -> bool {
    character.is_whitespace() || ",;()[]{}<>\"'=|/".contains(character)
}

fn is_ip(token: &str) -> bool {
    let address = token
        .split_once('%')
        .map_or(token, |(address, _zone)| address);
    address.parse::<IpAddr>().is_ok() || address.parse::<SocketAddr>().is_ok()
}

fn is_email(token: &str) -> bool {
    token.split_once('@').is_some_and(|(local, domain)| {
        !local.is_empty()
            && domain.contains('.')
            && !domain.starts_with('.')
            && !domain.contains('@')
            && domain
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || ".-".contains(character))
    })
}

fn is_auth_scheme(token: &str) -> bool {
    token.eq_ignore_ascii_case("bearer") || token.eq_ignore_ascii_case("basic")
}

/// A JSON web token: three base64url parts, the first a JSON object.
fn is_web_token(token: &str) -> bool {
    let parts: Vec<&str> = token.split('.').collect();
    parts.len() == 3
        && token.starts_with("eyJ")
        && parts.iter().all(|part| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|character| character.is_ascii_alphanumeric() || "-_".contains(character))
        })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn secrets_and_network_details_are_removed_and_hardware_identifiers_stay() {
        let mut document = json!({
            "@odata.id": "/redfish/v1/Managers/BMC/EthernetInterfaces/eth0",
            "HostName": "bmc-01",
            "FQDN": "bmc-01.example.com",
            "MACAddress": "00:11:22:33:44:55",
            "IPv4Addresses": [
                {"Address": "192.0.2.10", "SubnetMask": "255.255.255.0", "Gateway": "192.0.2.1"}
            ],
            "IPv6Addresses": [{"Address": "2001:db8::10", "PrefixLength": 64}],
            "NameServers": ["192.0.2.53"],
            "NTP": {"NTPServers": ["ntp.example.com"], "ProtocolEnabled": true},
            "SNMP": {"CommunityStrings": [{"Name": "public", "CommunityString": "s3cret"}]},
            "Password": "hunter2",
            "PasswordChangeRequired": true,
            "SessionToken": "abc123",
            "SerialNumber": "SYNTHETIC-1",
            "UUID": "00000000-0000-4000-8000-000000000001",
            "Version": "1.2.3.4",
            "FirmwareVersion": "10.0.0.1",
            "Description": "Reached 192.0.2.20:443 and fe80::1%eth0, see 2001:db8::1.",
            "Message": "Authorization: Bearer opaque-token-value",
            "SMTP": {"ServerAddress": "smtp.example.com", "FromAddress": "bmc@example.com"},
            "Certificate": "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----",
            "Oem": {"Jwt": "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJl"}
        });

        redact(&mut document);

        let text = document.to_string();
        for secret in [
            "bmc-01",
            "192.0.2",
            "255.255.255.0",
            "2001:db8",
            "fe80::1",
            "ntp.example.com",
            "s3cret",
            "hunter2",
            "abc123",
            "opaque-token-value",
            "MIIE",
            "eyJhbGci",
            "smtp.example.com",
            "bmc@example.com",
        ] {
            assert!(!text.contains(secret), "{secret} left in {text}");
        }
        assert_eq!(document["SNMP"]["CommunityStrings"][0]["Name"], REDACTED);
        assert_eq!(document["IPv6Addresses"][0]["PrefixLength"], 64);
        assert_eq!(document["PasswordChangeRequired"], true);
        assert_eq!(document["NTP"]["ProtocolEnabled"], true);
        for (property, kept) in [
            (
                "@odata.id",
                "/redfish/v1/Managers/BMC/EthernetInterfaces/eth0",
            ),
            ("MACAddress", "00:11:22:33:44:55"),
            ("SerialNumber", "SYNTHETIC-1"),
            ("UUID", "00000000-0000-4000-8000-000000000001"),
            ("Version", "1.2.3.4"),
            ("FirmwareVersion", "10.0.0.1"),
        ] {
            assert_eq!(document[property], kept, "{property}");
        }
        assert_eq!(
            document["Description"],
            "Reached [REDACTED] and [REDACTED], see [REDACTED]."
        );
        assert_eq!(document["Message"], "Authorization: Bearer [REDACTED]");
    }

    #[test]
    fn text_keeps_everything_that_is_not_an_address_or_secret() {
        for kept in [
            "chassis collection: missing field `Name` at line 1 column 20",
            "/redfish/v1/Chassis?$skip=50",
            "Base.1.12.InvalidURI",
            "MAC 00:11:22:33:44:55 is not on the BMC",
            "status 404 after 120 ms",
        ] {
            assert_eq!(redact_text(kept), kept);
        }
        assert_eq!(
            redact_text("connect to 10.1.2.3:443 failed (os error 61)"),
            "connect to [REDACTED] failed (os error 61)"
        );
    }

    #[test]
    fn redacting_twice_changes_nothing_more() {
        let mut document = json!({"HostName": "bmc-01", "Description": "at 192.0.2.1"});
        redact(&mut document);
        let once = document.clone();
        redact(&mut document);
        assert_eq!(document, once);
    }
}
