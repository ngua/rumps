# Server Auth Spec

## Purpose

Defines the RUMPS server authentication system: the extractor-based auth model, the `auth::Validator` trait and `auth::Method` enum, bearer token validation, token source resolution, and auth configuration.

## Requirements

### Requirement: Extractor-based authentication
Authentication SHALL be implemented as an Axum extractor (`impl FromRequestParts`) that produces a typed `Auth` value. Handlers that require authentication declare `Auth` in their parameter list; handlers that do not (e.g. `health`) simply omit it. No Tower middleware layer is used for auth. `status` requires auth because it exposes operational details.

The `Auth` extractor SHALL delegate to an `Arc<dyn auth::Validator>` stored in `AppState`. It SHALL NOT contain any auth-scheme-specific logic itself.

#### Scenario: Auth-required handler
- **WHEN** a `POST /rpc` request arrives with a `global.get` op and no valid authentication
- **THEN** the `Auth` extractor rejects the request with `401` before the handler body executes

#### Scenario: Health endpoint bypasses auth
- **WHEN** a `GET /health` request arrives without authentication
- **THEN** the request succeeds with `200` because the handler does not extract `Auth`

#### Scenario: Status endpoint requires auth
- **WHEN** a `GET /status` request arrives without valid authentication
- **THEN** the request is rejected with `401` because the handler extracts `Auth`

### Requirement: `auth::Validator` trait, `auth::Method` enum, and `auth::BearerSource`
The `auth` module SHALL define a `Validator` trait, a `Method` enum, and a `BearerSource` enum:

```rust
pub trait Validator: Send + Sync + 'static {
    fn validate(&self, parts: &Parts) -> Result<()>;
}

pub enum Method {
    None,
    Bearer(BearerSource),
}

pub enum BearerSource {
    UnsafeLiteral(String),
    Env(String),
    File(PathBuf),
}
```

`auth::Method` carries the data for the two built-in auth schemes. `auth::BearerSource` abstracts over token provenance so that secrets need not appear in config files or source code. `auth::Validator` is the extension point for arbitrary schemes. The `Auth` extractor calls `state.validator.validate(parts)` and is agnostic to which scheme is in use.

#### Scenario: Validator called on every protected request
- **WHEN** a request reaches a handler that extracts `Auth`
- **THEN** the `Auth` extractor calls `state.validator.validate(parts)` and succeeds or rejects based on the result

### Requirement: `Server::auth()` builder method
`Server::auth(v: impl Into<Arc<dyn auth::Validator>>)` SHALL accept both built-in methods and custom validators through a single entry point. `TryFrom<auth::Method> for Arc<dyn auth::Validator>` SHALL resolve `Method::None` to a no-op validator and `Method::Bearer(source)` to a bearer token validator by calling `BearerSource::resolve()`. `From<T: auth::Validator> for Arc<dyn auth::Validator>` SHALL allow custom validators to be passed directly.

The old `no_auth: bool` field on `Server` and `AppState` SHALL be removed. `Method::None` replaces it.

#### Scenario: Server with bearer auth
- **WHEN** `Server::new(config).auth(auth::Method::Bearer(BearerSource::Env("MY_TOKEN".into())))` is called and `MY_TOKEN` is set to `"secret"`
- **THEN** the server resolves the token from the env var and validates requests against `"secret"`

#### Scenario: Server with no auth
- **WHEN** `Server::new(config).auth(auth::Method::None)` is called
- **THEN** all requests pass the `Auth` extractor, and a warning is printed to stderr on startup

#### Scenario: Server with custom validator
- **WHEN** `Server::new(config).auth(my_jwt_validator)` is called with a custom `auth::Validator` impl
- **THEN** the server uses that validator for all auth-required handlers

#### Scenario: Server without `.auth()` call
- **WHEN** `Server::new(config).run().await` is called without `.auth()`
- **THEN** the server refuses to start with an error explaining that auth must be configured

### Requirement: Built-in bearer token validation
The built-in bearer validator SHALL read the `Authorization: Bearer <token>` header and compare against the configured token.

#### Scenario: Valid bearer token
- **WHEN** a request includes `Authorization: Bearer <correct-token>`
- **THEN** the validator succeeds

#### Scenario: Invalid bearer token
- **WHEN** a request includes `Authorization: Bearer <wrong-token>`
- **THEN** the validator returns `401` with `{"error": "invalid authentication token"}`

#### Scenario: Missing authorization header
- **WHEN** a request to a protected endpoint lacks the `Authorization` header
- **THEN** the validator returns `401` with `{"error": "authentication required"}`

### Requirement: Bearer source resolution
`BearerSource` SHALL support three token sources, each resolved at startup before the server binds:
- `UnsafeLiteral(String)`: uses the string directly (dev/testing only)
- `Env(String)`: reads the named environment variable
- `File(PathBuf)`: reads the file contents and trims whitespace

`BearerSource::resolve(&self) -> Result<String>` SHALL be fallible. Missing environment variables and unreadable files SHALL produce descriptive errors at startup. The resolved plaintext token is passed to `BearerValidator`; `BearerSource` is not retained after resolution.

#### Scenario: Bearer token from environment variable
- **WHEN** the config specifies `token_env = "RUMPS_AUTH_TOKEN"` and the env var `RUMPS_AUTH_TOKEN` is set to `"s3cret"`
- **THEN** the server resolves the token to `"s3cret"` and validates requests against it

#### Scenario: Bearer token from file
- **WHEN** the config specifies `token_file = "/run/secrets/rumps"` and that file contains `"file-token\n"`
- **THEN** the server resolves the token to `"file-token"` (trimmed) and validates requests against it

#### Scenario: Bearer token from literal
- **WHEN** the config specifies `token = "dev-secret"`
- **THEN** the server resolves the token to `"dev-secret"` via `BearerSource::UnsafeLiteral`

#### Scenario: Missing environment variable
- **WHEN** the config specifies `token_env = "MISSING_VAR"` and that env var is not set
- **THEN** the server refuses to start with an error naming the missing variable

#### Scenario: Unreadable token file
- **WHEN** the config specifies `token_file = "/nonexistent/path"`
- **THEN** the server refuses to start with an error naming the unreadable path

### Requirement: Auth configuration
Auth configuration SHALL live in the server config file (TOML). The `[auth]` section with `method = "bearer"` SHALL accept exactly one of `token`, `token_env`, or `token_file`. `Config::resolve()` SHALL validate that exactly one source is present and construct the corresponding `BearerSource`. If zero or more than one source is set, resolution SHALL fail with a descriptive error.

`main.rs` reads the config and calls `Config::resolve()`: if `--no-auth` is passed, `Method::None`; otherwise, the resolved config produces `Method::Bearer(source)`.

#### Scenario: Bearer token source in config (env var)
- **WHEN** the server config contains `[auth]\nmethod = "bearer"\ntoken_env = "RUMPS_AUTH_TOKEN"`
- **THEN** `Config::resolve()` constructs `BearerSource::Env("RUMPS_AUTH_TOKEN".into())`

#### Scenario: Multiple token sources in config
- **WHEN** the server config contains both `token = "x"` and `token_env = "Y"` under `[auth]`
- **THEN** `Config::resolve()` fails with an error explaining that exactly one token source must be set

#### Scenario: No token source in config
- **WHEN** the server config contains `[auth]\nmethod = "bearer"` with no `token`, `token_env`, or `token_file`
- **THEN** `Config::resolve()` fails with an error explaining that a token source is required

#### Scenario: `--no-auth` flag
- **WHEN** the server is started with `--no-auth`
- **THEN** `main.rs` passes `auth::Method::None` to `Server::auth()`, and a warning is printed to stderr

#### Scenario: Refuse to start without auth config
- **WHEN** the server is started without `--no-auth` and no auth configuration is present
- **THEN** the server refuses to start and prints an error explaining that auth must be configured or `--no-auth` must be passed

### Requirement: Custom validator rejection
Custom validators return errors through the same `Result` type as built-in validators.

#### Scenario: Custom validator rejection
- **WHEN** a custom validator returns `Err`
- **THEN** the `Auth` extractor returns `401` with the error message from the validator
