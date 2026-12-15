-- Only a customer's claim can be frozen. A freeze is a per-customer control
-- (fraud, compliance, a dispute); freezing an internal account would stall
-- every flow that touches it, and freezing the pooled FBO deposit would halt
-- funding and payouts for every customer at once. The service refuses it too;
-- this is the rule no code path can forget.
ALTER TABLE accounts
    ADD CONSTRAINT only_claims_can_be_frozen
    CHECK (status <> 'frozen' OR type = 'customer_claim');
