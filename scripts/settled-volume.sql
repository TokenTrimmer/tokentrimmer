-- Experimental hosted-mode fixture. Disposable PostgreSQL 15+ ONLY.
-- Not a gateway migration: installation takes a write lock and requires Cloud
-- tables. Never enable on a live cluster without a reviewed online backfill,
-- grants, retention, write-amplification and recovery plan.
BEGIN;
LOCK TABLE public.request_logs IN SHARE ROW EXCLUSIVE MODE;
CREATE TABLE public.gateway_settled_volume (
  org_id uuid NOT NULL REFERENCES public.orgs(id) ON DELETE CASCADE,
  utc_month date NOT NULL,
  api_key_id uuid, -- NULL is the whole org, never a key
  served bigint NOT NULL CHECK (served >= 0),
  billable bigint NOT NULL CHECK (billable BETWEEN 0 AND served),
  UNIQUE NULLS NOT DISTINCT (org_id, utc_month, api_key_id)
);

-- Count exactly the inserted rows, not attempted retries (including ON
-- CONFLICT DO NOTHING) or callbacks. The ledger follows UTC request time,
-- not database session timezone or delayed write time. Never decrement
-- settled usage on log-retention deletes. No prompts, paths or identifiers
-- beyond the org/key pair used for enforcement.
CREATE FUNCTION public.tt_settled_volume_v1() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
  INSERT INTO public.gateway_settled_volume AS totals
  SELECT r.org_id, date_trunc('month', r.ts AT TIME ZONE 'UTC')::date, r.api_key_id,
         count(*), count(*) FILTER (WHERE NOT r.cached)
  FROM inserted_requests r
  JOIN public.orgs o ON o.id = r.org_id
  GROUP BY r.org_id, date_trunc('month', r.ts AT TIME ZONE 'UTC')::date,
           GROUPING SETS ((), (r.api_key_id))
  ORDER BY 1, 2, 3 NULLS FIRST
  ON CONFLICT (org_id, utc_month, api_key_id) DO UPDATE
    SET served = totals.served + excluded.served,
        billable = totals.billable + excluded.billable;
  RETURN NULL;
END;
$$;
CREATE TRIGGER tt_settled_volume_v1 AFTER INSERT ON public.request_logs
  REFERENCING NEW TABLE AS inserted_requests FOR EACH STATEMENT
  EXECUTE FUNCTION public.tt_settled_volume_v1();

-- Make existing usage visible before releasing the write lock. Fail on a
-- second install; do not mix an old aggregate with a new backfill.
INSERT INTO public.gateway_settled_volume
SELECT r.org_id, date_trunc('month', r.ts AT TIME ZONE 'UTC')::date, r.api_key_id,
       count(*), count(*) FILTER (WHERE NOT r.cached)
FROM public.request_logs r JOIN public.orgs o ON o.id = r.org_id
WHERE r.ts >= date_trunc('month', now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'
GROUP BY r.org_id, date_trunc('month', r.ts AT TIME ZONE 'UTC')::date,
         GROUPING SETS ((), (r.api_key_id));
COMMIT;
