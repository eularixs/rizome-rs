CREATE TYPE order_status AS ENUM ('draft', 'paid', 'it''s late');

CREATE DOMAIN email AS text
  DEFAULT 'none@example.test'
  NOT NULL
  CONSTRAINT email_has_at CHECK (VALUE ~ '@')
  CONSTRAINT email_short CHECK (length(VALUE) < 200);

CREATE DOMAIN positive_amount AS numeric(12, 2) CONSTRAINT positive_amount_check CHECK (VALUE > 0);

CREATE SEQUENCE invoice_no AS integer START WITH 1000 INCREMENT BY 5 MINVALUE 1 MAXVALUE 900000 CACHE 10 CYCLE;

CREATE SEQUENCE ticket_no;

CREATE TABLE customer (
  id bigserial PRIMARY KEY,
  address email,
  history order_status[] NOT NULL DEFAULT '{}'
);

CREATE TABLE invoice (
  id bigint PRIMARY KEY DEFAULT nextval('invoice_no'),
  customer_id bigint NOT NULL REFERENCES customer (id),
  status order_status NOT NULL DEFAULT 'draft',
  total positive_amount NOT NULL
);

CREATE VIEW open_invoice AS
  SELECT id, status, total FROM invoice WHERE status = 'draft';

CREATE MATERIALIZED VIEW customer_total AS
  SELECT customer_id, status, sum(total) AS total FROM invoice GROUP BY customer_id, status;

CREATE UNIQUE INDEX customer_total_key ON customer_total (customer_id, status);

CREATE VIEW big_customer AS
  SELECT customer_id FROM customer_total WHERE total > 1000;

CREATE FUNCTION is_paid(s order_status) RETURNS boolean
  LANGUAGE sql IMMUTABLE
  BEGIN ATOMIC
    SELECT s = 'paid';
  END;

CREATE PROCEDURE archive_invoices(before_id bigint)
  LANGUAGE plpgsql
  AS $$
BEGIN
  DELETE FROM invoice WHERE id < before_id AND status = 'paid';
END
$$;

REVOKE ALL ON PROCEDURE archive_invoices(bigint) FROM PUBLIC;
