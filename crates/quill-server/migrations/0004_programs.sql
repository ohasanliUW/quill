-- Programs: the tenants. A program is one card program of a fintech, run
-- through a processor and sponsored by a bank. Every account belongs to exactly
-- one program.
--
-- Each program has its own TigerBeetle ledger for each currency it works in, so
-- TigerBeetle itself refuses a transfer between two programs or two currencies.
-- Ledger ids are allocated from a sequence while the program is onboarded and
-- never change. A freeze is a transfer to a control account, and a transfer
-- needs both accounts on one ledger, so there is one control account per
-- ledger, and each belongs to a program (the API never shows them).
--
-- Quill has no releases yet, so accounts made before this migration (which
-- belong to no program and sit on per-currency ledgers) are not converted: it
-- refuses to run on a database that holds any, and tells you to reset the
-- database and TigerBeetle instead.

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM accounts WHERE type <> 'control') THEN
        RAISE EXCEPTION 'accounts made before programs cannot be migrated to per-program ledgers'
            USING HINT = 'reset the database and TigerBeetle (docker compose down -v)';
    END IF;
END $$;

-- The old system-wide control accounts, one per currency. Nothing refers to
-- them: control accounts are never frozen or closed.
DELETE FROM internal_accounts;
DELETE FROM accounts;

CREATE TYPE processor AS ENUM ('stripe', 'marqeta', 'direct');

-- A liability of our own, such as an amount owed to the card network. Customer
-- claims are liabilities too but have their own type. The value cannot be used
-- in the transaction that adds it, so kind_matches_type below compares the
-- type as text.
ALTER TYPE account_type ADD VALUE 'liability';

CREATE TABLE programs (
    id          text        PRIMARY KEY CHECK (id ~ '^[a-z0-9][a-z0-9_-]{0,62}$'),
    processor   processor   NOT NULL,
    created_at  timestamptz NOT NULL DEFAULT now()
);

CREATE SEQUENCE program_ledger_id_seq AS integer START 1;

CREATE TABLE program_ledgers (
    program_id  text        NOT NULL REFERENCES programs (id),
    currency    char(3)     NOT NULL CHECK (currency ~ '^[A-Z]{3}$'),
    -- TigerBeetle's ledger number. Never 0, which TigerBeetle rejects.
    ledger_id   integer     NOT NULL UNIQUE DEFAULT nextval('program_ledger_id_seq')
                            CHECK (ledger_id > 0),
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (program_id, currency),
    UNIQUE (program_id, currency, ledger_id)
);
ALTER SEQUENCE program_ledger_id_seq OWNED BY program_ledgers.ledger_id;

ALTER TABLE accounts
    ADD COLUMN program_id text NOT NULL REFERENCES programs (id),
    ADD CONSTRAINT accounts_id_program_key UNIQUE (id, program_id),
    -- An account is on the ledger of its own program and currency.
    ADD FOREIGN KEY (program_id, currency, tb_ledger)
        REFERENCES program_ledgers (program_id, currency, ledger_id),
    DROP CONSTRAINT kind_matches_type,
    ADD CONSTRAINT kind_matches_type CHECK (kind = CASE type::text
        WHEN 'fbo'            THEN 'asset'::account_kind
        WHEN 'reserve'        THEN 'asset'::account_kind
        WHEN 'suspense'       THEN 'asset'::account_kind
        WHEN 'settlement'     THEN 'asset'::account_kind
        WHEN 'customer_claim' THEN 'liability'::account_kind
        WHEN 'liability'      THEN 'liability'::account_kind
        WHEN 'revenue'        THEN 'revenue'::account_kind
        WHEN 'expense'        THEN 'expense'::account_kind
        WHEN 'equity'         THEN 'equity'::account_kind
        WHEN 'control'        THEN 'equity'::account_kind
    END);

-- One control account per ledger: the counterparty of that ledger's freezes.
DROP INDEX one_control_account_per_currency;
CREATE UNIQUE INDEX one_control_account_per_ledger
    ON accounts (program_id, currency) WHERE type = 'control';

-- The ledger shape now includes the program.
CREATE OR REPLACE FUNCTION freeze_account_shape() RETURNS trigger AS $$
BEGIN
    IF (NEW.id, NEW.type, NEW.kind, NEW.currency, NEW.tb_ledger, NEW.tb_code, NEW.tb_flags,
        NEW.program_id)
       IS DISTINCT FROM
       (OLD.id, OLD.type, OLD.kind, OLD.currency, OLD.tb_ledger, OLD.tb_code, OLD.tb_flags,
        OLD.program_id)
    THEN
        RAISE EXCEPTION 'account % cannot change its ledger shape', OLD.id
            USING ERRCODE = 'integrity_constraint_violation',
                  HINT = 'TigerBeetle accounts are immutable';
    END IF;
    RETURN NEW;
END; $$ LANGUAGE plpgsql;

-- Internal accounts: names are unique within a program, control accounts
-- included. is_program_account says whether the account is physical, a real
-- account at the bank side, or only a book of ours. An FBO is the deposit at
-- the sponsor bank, so it is always physical.
ALTER TABLE internal_accounts
    DROP CONSTRAINT internal_accounts_name_key,
    ADD COLUMN program_id text NOT NULL,
    ADD COLUMN is_program_account boolean NOT NULL,
    ADD CONSTRAINT internal_accounts_program_name_key UNIQUE (program_id, name),
    ADD CONSTRAINT fbo_is_a_program_account CHECK (type <> 'fbo' OR is_program_account),
    ADD FOREIGN KEY (account_id, program_id) REFERENCES accounts (id, program_id);

-- The bank account itself is a fact about the world, so it stays unique
-- across programs (sponsor_bank, bank_account_number); only its owner is recorded.
ALTER TABLE custodial_accounts
    ADD COLUMN program_id text NOT NULL,
    ADD FOREIGN KEY (account_id, program_id) REFERENCES accounts (id, program_id),
    ADD CONSTRAINT custodial_accounts_id_program_key UNIQUE (account_id, program_id);

-- Claims: account numbers are unique within a program, and a claim is against
-- an FBO of its own program.
ALTER TABLE customer_accounts
    DROP CONSTRAINT customer_accounts_account_number_key,
    ADD COLUMN program_id text NOT NULL,
    ADD FOREIGN KEY (account_id, program_id) REFERENCES accounts (id, program_id),
    ADD FOREIGN KEY (custodial_account_id, program_id)
        REFERENCES custodial_accounts (account_id, program_id),
    ADD CONSTRAINT customer_accounts_program_number_key UNIQUE (program_id, account_number);
