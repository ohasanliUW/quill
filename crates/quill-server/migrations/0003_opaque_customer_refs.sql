-- Quill holds no customer identity. A customer is only ever the integrator's
-- own opaque reference, so the two identifiers on a claim are limited to the
-- characters of an id: letters, digits and `. _ : -`. That rules out the
-- spaces and `@` of a name or an email address. It cannot prove a value is
-- not personal (`jane.doe` passes), so integrators must still send ids.
ALTER TABLE customer_accounts
    ADD CONSTRAINT external_ref_is_an_opaque_id
        CHECK (external_ref ~ '^[A-Za-z0-9._:-]{1,200}$'),
    ADD CONSTRAINT account_number_is_an_opaque_id
        CHECK (account_number ~ '^[A-Za-z0-9._:-]{1,50}$');
