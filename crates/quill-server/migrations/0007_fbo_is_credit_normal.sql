-- The FBO is credit-normal. It is the bank's deposit as the bank and a BAI2
-- file see it: money in is a credit, and its balance is the sum of the
-- claims on it. So a debit that would take it below zero is refused, where
-- before a credit was, and its kind is a liability, not an asset.
--
-- TigerBeetle accounts are immutable, so an FBO made before this migration
-- keeps the old flags and cannot be converted. As with programs, Quill has no
-- releases yet: the migration refuses to run on a database that holds one.

DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM accounts WHERE type = 'fbo') THEN
        RAISE EXCEPTION 'an FBO made before it became credit-normal cannot be migrated'
            USING HINT = 'reset the database and TigerBeetle (docker compose down -v)';
    END IF;
END $$;

ALTER TABLE accounts
    DROP CONSTRAINT kind_matches_type,
    ADD CONSTRAINT kind_matches_type CHECK (kind = CASE type::text
        WHEN 'fbo'            THEN 'liability'::account_kind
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
