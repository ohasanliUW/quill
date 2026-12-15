-- Account metadata. Balances and the accounts themselves live in TigerBeetle;
-- `accounts.id` IS the TigerBeetle account id (big-endian u128 <-> uuid), so
-- the hot path never translates ids through this database.
--
-- Rows follow write-last, read-first: a row is staged as 'pending' here, the
-- account is created in TigerBeetle, and only then does the row become
-- 'active'. Only 'active' accounts may transact.

CREATE TYPE account_kind   AS ENUM ('asset', 'liability', 'equity', 'revenue', 'expense');
CREATE TYPE account_type   AS ENUM (
    'fbo', 'customer_claim', 'reserve', 'revenue', 'expense',
    'suspense', 'settlement', 'equity', 'control'
);
CREATE TYPE account_status AS ENUM ('pending', 'active', 'frozen', 'closed');

-- Currencies are not a table: the set is closed and each one's facts (ISO
-- code, exponent, TigerBeetle ledger number) are fixed, so they live in
-- quill_sdk::Currency. One TigerBeetle ledger per currency, numbered by ISO
-- 4217 numeric code; TigerBeetle rejects transfers between accounts on
-- different ledgers.

CREATE TABLE accounts (
    id          uuid           PRIMARY KEY,
    type        account_type   NOT NULL,
    kind        account_kind   NOT NULL,
    currency    char(3)        NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    -- What this row expects TigerBeetle to hold. Recorded so reconciliation
    -- can tell whether the two stores agree. TigerBeetle accounts cannot be
    -- edited, so none of these may change.
    tb_ledger   integer        NOT NULL CHECK (tb_ledger > 0),
    tb_code     smallint       NOT NULL CHECK (tb_code > 0),
    tb_flags    smallint       NOT NULL DEFAULT 0 CHECK (tb_flags >= 0),
    status      account_status NOT NULL DEFAULT 'pending',
    created_at  timestamptz    NOT NULL DEFAULT now(),
    activated_at timestamptz,
    frozen_at    timestamptz,
    closed_at    timestamptz,
    -- The pending transfer that closed the account in TigerBeetle. Unfreezing
    -- voids exactly this transfer.
    tb_closing_transfer_id uuid,

    UNIQUE (id, type, currency),

    CONSTRAINT kind_matches_type CHECK (kind = CASE type
        WHEN 'fbo'            THEN 'asset'::account_kind
        WHEN 'reserve'        THEN 'asset'::account_kind
        WHEN 'suspense'       THEN 'asset'::account_kind
        WHEN 'settlement'     THEN 'asset'::account_kind
        WHEN 'customer_claim' THEN 'liability'::account_kind
        WHEN 'revenue'        THEN 'revenue'::account_kind
        WHEN 'expense'        THEN 'expense'::account_kind
        WHEN 'equity'         THEN 'equity'::account_kind
        WHEN 'control'        THEN 'equity'::account_kind
    END),
    CONSTRAINT activated_iff_not_pending CHECK ((status = 'pending') = (activated_at IS NULL)),
    CONSTRAINT frozen_at_iff_frozen      CHECK ((status = 'frozen')  = (frozen_at IS NOT NULL)),
    CONSTRAINT closed_at_iff_closed      CHECK ((status = 'closed')  = (closed_at IS NOT NULL)),
    CONSTRAINT closing_transfer_iff_blocked
        CHECK ((status IN ('frozen', 'closed')) = (tb_closing_transfer_id IS NOT NULL))
);

-- Exactly one control account per currency: the counterparty of freeze transfers.
CREATE UNIQUE INDEX one_control_account_per_currency
    ON accounts (currency) WHERE type = 'control';

-- Internal accounts: the fintech's own books.
CREATE TABLE internal_accounts (
    account_id  uuid         PRIMARY KEY,
    type        account_type NOT NULL CHECK (type <> 'customer_claim'),
    currency    char(3)      NOT NULL,
    -- Colon-delimited path, kind first (book App. A): assets:fbo:sponsor-bank:usd
    name        text         NOT NULL UNIQUE,
    description text         NOT NULL DEFAULT '',
    FOREIGN KEY (account_id, type, currency) REFERENCES accounts (id, type, currency)
);

-- The bank-side facts of an FBO account.
CREATE TABLE custodial_accounts (
    account_id            uuid         PRIMARY KEY REFERENCES internal_accounts (account_id),
    type                  account_type NOT NULL CHECK (type = 'fbo'),
    currency              char(3)      NOT NULL,
    sponsor_bank          text         NOT NULL,
    -- The bank's number for the deposit account: theirs, not ours.
    bank_account_number   varchar(50)  NOT NULL,
    -- The entity that opened the account at the bank: the fintech.
    account_holder_name   varchar(100) NOT NULL,
    FOREIGN KEY (account_id, type, currency) REFERENCES accounts (id, type, currency),
    UNIQUE (sponsor_bank, bank_account_number),
    UNIQUE (account_id, currency)
);

-- Customer claims. Quill knows nothing about the person: `external_ref` is the
-- fintech's own identifier for them. Identity and KYC live outside the ledger.
CREATE TABLE customer_accounts (
    account_id            uuid         PRIMARY KEY,
    type                  account_type NOT NULL CHECK (type = 'customer_claim'),
    currency              char(3)      NOT NULL,
    -- The claim's number as the customer and sponsor bank see it. Never reused,
    -- never renumbered.
    account_number        varchar(50)  NOT NULL UNIQUE,
    external_ref          text         NOT NULL,
    custodial_account_id  uuid         NOT NULL,
    FOREIGN KEY (account_id, type, currency) REFERENCES accounts (id, type, currency),
    -- A claim is in the same currency as the deposit it is a claim on.
    FOREIGN KEY (custodial_account_id, currency)
        REFERENCES custodial_accounts (account_id, currency)
);

CREATE INDEX customer_accounts_external_ref_idx ON customer_accounts (external_ref);
CREATE INDEX customer_accounts_custodial_idx    ON customer_accounts (custodial_account_id);

-- Freeze, unfreeze and close. Each row is written in the same transaction as
-- the status change on `accounts`, before anything is sent to TigerBeetle, so
-- a crash leaves a row with tb_synced_at NULL that a sweep re-sends with the
-- same transfer ids. It doubles as the audit trail.
CREATE TABLE account_status_changes (
    id                uuid           PRIMARY KEY,
    account_id        uuid           NOT NULL REFERENCES accounts (id),
    from_status       account_status NOT NULL,
    to_status         account_status NOT NULL,
    reason            text           NOT NULL,
    -- freeze: the pending closing transfer. unfreeze: the void. close: the closing transfer.
    tb_transfer_id    uuid           NOT NULL UNIQUE,
    -- unfreeze: the closing transfer being voided.
    tb_pending_id     uuid,
    -- close: where the balance is swept, and the sweep transfer.
    sweep_to          uuid           REFERENCES accounts (id),
    tb_sweep_transfer_id uuid        UNIQUE,
    requested_at      timestamptz    NOT NULL DEFAULT now(),
    tb_synced_at      timestamptz,
    CHECK (from_status <> to_status),
    CHECK ((to_status = 'closed') = (sweep_to IS NOT NULL)),
    CHECK ((sweep_to IS NULL) = (tb_sweep_transfer_id IS NULL)),
    CHECK ((from_status = 'frozen' AND to_status = 'active') = (tb_pending_id IS NOT NULL))
);

CREATE INDEX account_status_changes_unsynced_idx
    ON account_status_changes (requested_at) WHERE tb_synced_at IS NULL;
CREATE INDEX account_status_changes_account_idx
    ON account_status_changes (account_id, requested_at);

-- Triggers: invariants a code path must not be able to forget.

CREATE FUNCTION freeze_account_shape() RETURNS trigger AS $$
BEGIN
    IF (NEW.id, NEW.type, NEW.kind, NEW.currency, NEW.tb_ledger, NEW.tb_code, NEW.tb_flags)
       IS DISTINCT FROM
       (OLD.id, OLD.type, OLD.kind, OLD.currency, OLD.tb_ledger, OLD.tb_code, OLD.tb_flags)
    THEN
        RAISE EXCEPTION 'account % cannot change its ledger shape', OLD.id
            USING ERRCODE = 'integrity_constraint_violation',
                  HINT = 'TigerBeetle accounts are immutable';
    END IF;
    RETURN NEW;
END; $$ LANGUAGE plpgsql;

CREATE TRIGGER accounts_frozen_shape BEFORE UPDATE ON accounts
    FOR EACH ROW EXECUTE FUNCTION freeze_account_shape();

CREATE FUNCTION check_status_transition() RETURNS trigger AS $$
BEGIN
    IF NEW.status = OLD.status THEN
        RETURN NEW;
    END IF;
    IF NOT ((OLD.status, NEW.status) IN (
            ('pending', 'active'),
            ('active', 'frozen'), ('active', 'closed'),
            ('frozen', 'active'), ('frozen', 'closed')))
    THEN
        RAISE EXCEPTION 'account % cannot go from % to %', OLD.id, OLD.status, NEW.status
            USING ERRCODE = 'integrity_constraint_violation';
    END IF;
    IF NEW.type = 'control' AND NEW.status IN ('frozen', 'closed') THEN
        RAISE EXCEPTION 'control account % cannot be %', OLD.id, NEW.status
            USING ERRCODE = 'integrity_constraint_violation',
                  HINT = 'every freeze in this currency depends on it';
    END IF;
    RETURN NEW;
END; $$ LANGUAGE plpgsql;

CREATE TRIGGER accounts_status_transitions BEFORE UPDATE ON accounts
    FOR EACH ROW EXECUTE FUNCTION check_status_transition();

CREATE FUNCTION freeze_account_number() RETURNS trigger AS $$
BEGIN
    IF NEW.account_number <> OLD.account_number THEN
        RAISE EXCEPTION 'customer account % cannot be renumbered to %',
            OLD.account_number, NEW.account_number
            USING ERRCODE = 'integrity_constraint_violation',
                  HINT = 'the bank reports balances under the old number';
    END IF;
    RETURN NEW;
END; $$ LANGUAGE plpgsql;

CREATE TRIGGER customer_accounts_frozen_number BEFORE UPDATE ON customer_accounts
    FOR EACH ROW EXECUTE FUNCTION freeze_account_number();
