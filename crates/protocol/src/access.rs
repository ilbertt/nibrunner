use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum AccessPolicy {
    Public,
    Basic(BasicAccessPolicy),
    Jwt(JwtAccessPolicy),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BasicAccessPolicy {
    /// A nonblank username of up to 255 UTF-8 bytes without colons or control characters.
    #[cfg_attr(
        feature = "schema",
        schemars(
            length(min = 1, max = 255),
            regex(pattern = r"^[^:\u0000-\u001f\u007f-\u009f]+$")
        )
    )]
    pub username: crate::SecretString,
    /// A bcrypt hash with cost 10 through 12.
    #[cfg_attr(
        feature = "schema",
        schemars(length(equal = 60), regex(pattern = r"^\$2[by]\$1[012]\$[./A-Za-z0-9]{53}$"))
    )]
    pub password_hash: crate::SecretString,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct JwtAccessPolicy {
    pub token: JwtTokenSource,
    pub issuer: String,
    pub audiences: Vec<String>,
    /// Supplied PEM public keys or an HTTPS JWKS endpoint.
    pub public_keys: JwtPublicKeys,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged, deny_unknown_fields)]
pub enum JwtPublicKeys {
    Pem(Vec<String>),
    Jwks { url: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct JwtTokenSource {
    pub header: String,
    pub format: JwtTokenFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum JwtTokenFormat {
    Raw,
    Bearer,
}
