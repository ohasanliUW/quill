-- Mirrors are gone. A program's ledgers stay named and apart, and what the two
-- sides agree on is for reconciliation to say, not for the accounts to declare.
-- Nothing is left to carry a pair's canonical id or its name.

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

ALTER TABLE accounts DROP COLUMN tb_user_data_128;
ALTER TABLE internal_accounts DROP COLUMN mirror;
