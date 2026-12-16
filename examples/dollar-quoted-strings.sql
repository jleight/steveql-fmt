SELECT   id
        ,$$done; ship it$$  AS  note
        ,$q$it's$q$         AS  quoted
FROM    tasks;

CREATE OR REPLACE FUNCTION touch_updated_at()
RETURNS     TRIGGER
LANGUAGE    plpgsql
AS $fn$
BEGIN
    NEW.updated_at := now();
    RETURN NEW;
END
$fn$;
