CREATE OR REPLACE FUNCTION touch_updated_at()
RETURNS     TRIGGER
LANGUAGE    plpgsql
AS $$
BEGIN
    NEW.updated_at := now();
    RETURN NEW;
END
$$;

CREATE FUNCTION billing.add_tax(
     amount NUMERIC
    ,rate   NUMERIC DEFAULT 0.07
)
RETURNS     NUMERIC
LANGUAGE    sql
IMMUTABLE
PARALLEL    SAFE
AS $$
    SELECT  amount * (1 + rate)
$$;

CREATE FUNCTION is_active(
    account_id  BIGINT
)
RETURNS     BOOLEAN
LANGUAGE    sql
STABLE
AS $$
    SELECT  status = 'active'
    FROM    accounts
    WHERE   id = account_id
$$;

CREATE FUNCTION archive_account(
    p_account_id    BIGINT
)
RETURNS     VOID
LANGUAGE    sql
AS $$
    UPDATE  accounts
    SET     archived_at = NOW()
    WHERE   id = p_account_id;

    DELETE
    FROM    sessions
    WHERE   account_id = p_account_id;
$$;
