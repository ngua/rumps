## ADDED Requirements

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

### Requirement: `auth::Validator` trait and `auth::Method` enum
The `auth` module SHALL define a `Validator` trait and a `Method` enum:

```rust
pub trait Validator: Send + Sync + 'static {
    fn validate(&self, parts: &Parts) -> Result<()>;
}

pub enum Method {
    None,
    Bearer(String),
}
```

`auth::Method` carries the data for the two built-in auth schemes. `auth::Validator` is the extension point for arbitrary schemes. The `Auth` extractor calls `state.validator.validate(parts)` and is agnostic to which scheme is in use.

#### Scenario: Validator called on every protected request
- **WHEN** a request reaches a handler that extracts `Auth`
- **THEN** the `Auth` extractor calls `state.validator.validate(parts)` and succeeds or rejects based on the result

### Requirement: `Server::auth()` builder method
`Server::auth(v: impl Into<Arc<dyn auth::Validator>>)` SHALL accept both built-in methods and custom validators through a single entry point. `From<auth::Method> for Arc<dyn auth::Validator>` SHALL resolve `Method::None` to a no-op validator and `Method::Bearer(token)` to a bearer token validator. `From<T: auth::Validator> for Arc<dyn auth::Validator>` SHALL allow custom validators to be passed directly.

The old `no_auth: bool` field on `Server` and `AppState` SHALL be removed. `Method::None` replaces it.

#### Scenario: Server with bearer auth
- **WHEN** `Server::new(config).auth(auth::Method::Bearer("secret".into()))` is called
- **THEN** the server validates requests against the bearer token `"secret"`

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

### Requirement: Auth configuration
Auth configuration SHALL live in the server config file (TOML). The config SHALL specify the auth method and its parameters (e.g. bearer token value). `main.rs` reads the config and constructs the appropriate `auth::Method`: if `--no-auth` is passed, `Method::None`; otherwise, it reads `config.auth` and constructs `Method::Bearer(token)`.

#### Scenario: Bearer token in config
- **WHEN** the server config contains `[auth]\nmethod = "bearer"\ntoken = "secret123"`
- **THEN** `main.rs` constructs `auth::Method::Bearer("secret123".into())` and passes it to `Server::auth()`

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
