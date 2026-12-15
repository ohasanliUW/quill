-- Named ledgers: a program can hold more than one TigerBeetle ledger per
-- currency. `core` is the program's own books, the one every earlier ledger
-- becomes. Another name, such as `external`, is a separate ledger for what the
-- outside world reports (banks, treasury, network settlement files), kept apart
-- so that a transfer in one cannot touch the other.
--
-- Two accounts on different ledgers can mirror each other. Both carry the same
-- canonical id in TigerBeetle's user_data_128, derived from the program and the
-- mirror's name, so a report can pair them and compare their balances.

ALTER TABLE program_ledgers
    ADD COLUMN name text NOT NULL DEFAULT 'core'
        CHECK (name ~ '^[a-z0-9][a-z0-9_-]{0,31}$'),
    DROP CONSTRAINT program_ledgers_pkey,
    ADD PRIMARY KEY (program_id, currency, name);

-- The id TigerBeetle holds in user_data_128, or null for zero. Like the rest of
-- the ledger shape it is fixed once the account exists.
ALTER TABLE accounts ADD COLUMN tb_user_data_128 uuid;

CREATE OR REPLACE FUNCTION freeze_account_shape() RETURNS trigger AS $$
BEGIN
    IF (NEW.id, NEW.type, NEW.kind, NEW.currency, NEW.tb_ledger, NEW.tb_code, NEW.tb_flags,
        NEW.program_id, NEW.tb_user_data_128)
       IS DISTINCT FROM
       (OLD.id, OLD.type, OLD.kind, OLD.currency, OLD.tb_ledger, OLD.tb_code, OLD.tb_flags,
        OLD.program_id, OLD.tb_user_data_128)
    THEN
        RAISE EXCEPTION 'account % cannot change its ledger shape', OLD.id
            USING ERRCODE = 'integrity_constraint_violation',
                  HINT = 'TigerBeetle accounts are immutable';
    END IF;
    RETURN NEW;
END; $$ LANGUAGE plpgsql;

-- The name of the mirror, as written in the program file. Kept to compare a
-- repeated request with the account, and to show.
ALTER TABLE internal_accounts
    ADD COLUMN mirror text CHECK (mirror ~ '^[a-z0-9][a-z0-9_:-]{0,99}$');

-- A control account serves one ledger, and a program can now have several per
-- currency.
DROP INDEX one_control_account_per_ledger;
CREATE UNIQUE INDEX one_control_account_per_ledger
    ON accounts (tb_ledger) WHERE type = 'control';
