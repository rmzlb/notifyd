-- Message content leaves `jobs.payload` once nothing can read it again
-- (src/redaction.rs).
--
-- The payload held every message in clear for as long as the row lived:
-- bodies, subjects, rendered HTML, template variables, one-time links sent
-- by SMS, attachments. Sent jobs stayed 7 days, failed ones 30, bounced
-- e-mails forever. After the provider accepted a message only metadata is
-- read again: the e-mail envelope (`cc`, `reply_to`) for GET /v1/jobs/:id
-- and the `tags` for the template metrics. The two functions below are the
-- single definition of what stays; the worker calls the first one in the
-- write that records a send, and the second one hourly for the jobs a
-- human could still have retried.

-- The payload with only the keys a post-send reader uses, plus when the
-- content left and how many bytes it was. Already-redacted payloads are
-- returned as they are, so a second pass changes nothing.
CREATE OR REPLACE FUNCTION redact_job_payload(payload jsonb) RETURNS jsonb
LANGUAGE sql STABLE AS $$
    SELECT CASE
        WHEN jsonb_typeof(payload) <> 'object' OR payload ? 'redacted_at' THEN payload
        ELSE COALESCE(
                 (SELECT jsonb_object_agg(key, value) FROM jsonb_each(payload)
                   WHERE key IN ('cc', 'reply_to', 'tags')),
                 '{}'::jsonb)
             || jsonb_build_object(
                 'redacted_at', now(),
                 'content_bytes', octet_length((payload - ARRAY['cc', 'reply_to', 'tags'])::text))
    END
$$;

-- Every job in a final state whose content nothing can read any more:
-- `sent` and `bounced` at once (a bounce only follows a send); `failed` and
-- `cancelled` once the manual retry window after their last attempt is
-- over. A job the worker may still run (`pending`, `retry`, `processing`)
-- keeps its content. Returns how many rows changed.
CREATE OR REPLACE FUNCTION redact_final_job_payloads(retry_window interval) RETURNS bigint
LANGUAGE sql AS $$
    WITH redacted AS (
        UPDATE jobs
           SET payload = redact_job_payload(payload)
         WHERE NOT (payload ? 'redacted_at')
           AND (status IN ('sent', 'bounced')
                OR (status IN ('failed', 'cancelled')
                    AND COALESCE(claimed_at, scheduled_at, created_at) < now() - retry_window))
     RETURNING 1
    )
    SELECT count(*) FROM redacted
$$;

-- Existing rows: the same rule, with the retry window the worker applies.
SELECT redact_final_job_payloads(interval '7 days');
