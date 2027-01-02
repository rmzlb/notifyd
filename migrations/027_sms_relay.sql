-- An SMS smsmode accepts, then refuses in its delivery report, leaves again
-- through the fallback provider (src/sms_relay.rs). The refused message's id
-- stays on the job: the worker then asks the fallback only, and a repeated
-- report about that message changes nothing.
ALTER TABLE jobs ADD COLUMN IF NOT EXISTS refused_message_id TEXT;

-- The hourly sweep of migration 026, which now leaves alone an SMS smsmode
-- accepted less than ten minutes ago and has not reported on: its text may
-- still have to leave through the fallback.
CREATE OR REPLACE FUNCTION redact_final_job_payloads(retry_window interval) RETURNS bigint
LANGUAGE sql AS $$
    WITH redacted AS (
        UPDATE jobs
           SET payload = redact_job_payload(payload)
         WHERE NOT (payload ? 'redacted_at')
           AND (status = 'bounced'
                OR (status = 'sent'
                    AND NOT (channel = 'sms' AND provider = 'smsmode' AND delivered_at IS NULL
                             AND sent_at > now() - interval '10 minutes'))
                OR (status IN ('failed', 'cancelled')
                    AND COALESCE(claimed_at, scheduled_at, created_at) < now() - retry_window))
     RETURNING 1
    )
    SELECT count(*) FROM redacted
$$;
