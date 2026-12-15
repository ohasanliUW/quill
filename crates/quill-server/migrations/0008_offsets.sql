-- Paired ledgers and offsets.
--
-- A paired ledger keeps one rule: every movement on an account held for someone
-- (a customer claim, a loan, a payable) is matched by a movement on the cash
-- account that backs it. Each account says how it pairs, once, and the
-- transfer service books the cash leg.
--
--   account  the named internal account is this one's cash (offset_account_id)
--   none     no cash moves with this account
--   self     the account is cash
--
-- An FBO has no row value: it is always cash. A customer claim pairs with its
-- custodial account. Both live in Postgres only, so unlike the ledger shape an
-- offset could change, but it never does: a repeated open must match it.

ALTER TABLE program_ledgers
    ADD COLUMN paired boolean NOT NULL DEFAULT false;

ALTER TABLE internal_accounts
    ADD COLUMN offset_kind text CHECK (offset_kind IN ('account', 'none', 'self')),
    ADD COLUMN offset_account_id uuid REFERENCES internal_accounts (account_id),
    ADD CONSTRAINT offset_target_iff_account
        CHECK ((offset_kind = 'account') = (offset_account_id IS NOT NULL));
