-- Deterministic PostgreSQL fixture for tests/postgres_live.rs and CI.
-- Load into an empty database (named pgrs_demo by default):
--   psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f tests/fixtures/seed_postgres.sql

BEGIN;

CREATE TABLE public.users (
    id integer NOT NULL,
    name text NOT NULL,
    email text NOT NULL,
    active boolean DEFAULT true NOT NULL,
    balance numeric(10,2) DEFAULT 0 NOT NULL,
    tags text[],
    meta jsonb,
    avatar bytea,
    created_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT users_pkey PRIMARY KEY (id),
    CONSTRAINT users_email_key UNIQUE (email)
);

CREATE TABLE public.orders (
    id bigint NOT NULL,
    user_id integer NOT NULL,
    status text NOT NULL,
    total numeric(10,2) NOT NULL,
    placed_at timestamptz DEFAULT now() NOT NULL,
    CONSTRAINT orders_pkey PRIMARY KEY (id),
    CONSTRAINT orders_user_id_fkey FOREIGN KEY (user_id) REFERENCES public.users(id)
);

CREATE SEQUENCE public.users_id_seq AS integer START WITH 1 INCREMENT BY 1 NO MINVALUE NO MAXVALUE CACHE 1;
ALTER SEQUENCE public.users_id_seq OWNED BY public.users.id;
ALTER TABLE ONLY public.users ALTER COLUMN id SET DEFAULT nextval('public.users_id_seq'::regclass);

CREATE SEQUENCE public.orders_id_seq START WITH 1 INCREMENT BY 1 NO MINVALUE NO MAXVALUE CACHE 1;
ALTER SEQUENCE public.orders_id_seq OWNED BY public.orders.id;
ALTER TABLE ONLY public.orders ALTER COLUMN id SET DEFAULT nextval('public.orders_id_seq'::regclass);

CREATE VIEW public.active_users AS
    SELECT id, name, email FROM public.users WHERE active;

INSERT INTO public.users
    (id, name, email, active, balance, tags, meta, avatar, created_at)
VALUES
    (1, 'Ada Lovelace', 'ada@example.com', true, 1234.50,
     ARRAY['math', 'pioneer'], '{"tier":"gold","age":36}'::jsonb,
     decode('deadbeef', 'hex'), '2024-01-01 09:00:00+00'),
    (2, 'Grace Hopper', 'grace@example.com', true, 9876.54,
     ARRAY['navy'], '{"tier":"gold"}'::jsonb,
     NULL, '2024-01-02 09:00:00+00'),
    (3, '张三', 'zhang@example.com', false, 0.00,
     ARRAY['中文'], NULL,
     NULL, '2024-01-03 09:00:00+00');

INSERT INTO public.orders (id, user_id, status, total, placed_at)
SELECT g,
       (g % 3) + 1,
       CASE g % 4
           WHEN 0 THEN 'pending'
           WHEN 1 THEN 'paid'
           WHEN 2 THEN 'shipped'
           ELSE 'cancelled'
       END,
       ((g * 37) % 1000)::numeric / 10 + 1,
       '2024-01-01 00:00:00+00'::timestamptz + (g || ' minutes')::interval
FROM generate_series(1, 120) AS g;

SELECT setval('public.users_id_seq', (SELECT max(id) FROM public.users));
SELECT setval('public.orders_id_seq', (SELECT max(id) FROM public.orders));

COMMIT;
