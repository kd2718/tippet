-- Pagila-compatible test schema and seed dataset for Tippet integration tests.
-- Connection URL: postgres://tippet:tippet@localhost:5433/pagila

CREATE TYPE public.mpaa_rating AS ENUM (
    'G',
    'PG',
    'PG-13',
    'R',
    'NC-17'
);

CREATE DOMAIN public.year AS integer
    CONSTRAINT year_check CHECK ((VALUE >= 1901) AND (VALUE <= 2155));

CREATE TABLE public.language (
    language_id integer PRIMARY KEY,
    name character(20) NOT NULL,
    last_update timestamptz NOT NULL DEFAULT '2026-01-01 00:00:00+00'
);

INSERT INTO public.language (language_id, name, last_update) VALUES
    (1, 'English',  '2026-01-01 00:00:00+00'),
    (2, 'Italian',  '2026-01-01 00:00:00+00'),
    (3, 'Japanese', '2026-01-01 00:00:00+00'),
    (4, 'Mandarin', '2026-01-01 00:00:00+00'),
    (5, 'French',   '2026-01-01 00:00:00+00'),
    (6, 'German',   '2026-01-01 00:00:00+00');

CREATE TABLE public.actor (
    actor_id integer PRIMARY KEY,
    first_name text NOT NULL,
    last_name text NOT NULL,
    last_update timestamptz NOT NULL
);

INSERT INTO public.actor (actor_id, first_name, last_name, last_update) VALUES
    (1,  'PENELOPE', 'GUINESS',     '2026-01-01 01:00:00+00'),
    (2,  'NICK',     'WAHLBERG',    '2026-01-01 02:00:00+00'),
    (3,  'ED',       'CHASE',       '2026-01-01 03:00:00+00'),
    (4,  'JENNIFER', 'DAVIS',       '2026-01-01 04:00:00+00'),
    (5,  'JOHNNY',   'LOLLOBRIGIDA','2026-01-01 05:00:00+00'),
    (6,  'BETTE',    'NICHOLSON',   '2026-01-01 06:00:00+00'),
    (7,  'GRACE',    'MOSTEL',      '2026-01-01 07:00:00+00'),
    (8,  'MATTHEW',  'JOHANSSON',   '2026-01-01 08:00:00+00'),
    (9,  'JOE',      'SWANK',       '2026-01-01 09:00:00+00'),
    (10, 'CHRISTIAN','GABLE',       '2026-01-01 10:00:00+00');

CREATE TABLE public.film (
    film_id integer PRIMARY KEY,
    title text NOT NULL,
    description text,
    release_year public.year,
    language_id smallint NOT NULL REFERENCES public.language(language_id),
    rental_duration smallint NOT NULL DEFAULT 3,
    rental_rate numeric(4,2) NOT NULL DEFAULT 4.99,
    length smallint,
    replacement_cost numeric(5,2) NOT NULL DEFAULT 19.99,
    rating public.mpaa_rating DEFAULT 'G',
    last_update timestamptz NOT NULL,
    special_features text[],
    fulltext tsvector NOT NULL
);

INSERT INTO public.film (
    film_id, title, description, release_year, language_id,
    rental_duration, rental_rate, length, replacement_cost,
    rating, last_update, special_features, fulltext
) VALUES
    (1, 'ACADEMY DINOSAUR', 'A Epic Drama of a Feminist And a Mad Scientist', 2006, 1,
     6, 0.99, 86, 20.99, 'PG', '2026-01-02 00:00:00+00',
     ARRAY['Deleted Scenes', 'Behind the Scenes'], to_tsvector('english', 'ACADEMY DINOSAUR')),
    (2, 'ACE GOLDFINGER', 'A Astounding Epistle of a Database Administrator And a Explorer', 2006, 1,
     3, 4.99, 48, 12.99, 'G', '2026-01-02 01:00:00+00',
     ARRAY['Trailers', 'Deleted Scenes'], to_tsvector('english', 'ACE GOLDFINGER')),
    (3, 'ADAPTATION HOLES', 'A Astounding Reflection of a Lumberjack And a Car', 2006, 1,
     7, 2.99, 50, 18.99, 'NC-17', '2026-01-02 02:00:00+00',
     ARRAY['Trailers', 'Deleted Scenes'], to_tsvector('english', 'ADAPTATION HOLES')),
    (4, 'AFFAIR PREJUDICE', NULL, 2006, 1,
     5, 2.99, 117, 26.99, 'G', '2026-01-02 03:00:00+00',
     NULL, to_tsvector('english', 'AFFAIR PREJUDICE')),
    (5, 'AFRICAN EGG', 'A Fast-Paced Documentary of a Pastry Chef And a Dentist', 2006, 1,
     6, 2.99, 130, 22.99, 'R', '2026-01-02 04:00:00+00',
     ARRAY['Deleted Scenes'], to_tsvector('english', 'AFRICAN EGG'));

CREATE TABLE public.tippet_type_coverage (
    id integer PRIMARY KEY,
    c_int2 smallint,
    c_int4 integer,
    c_int8 bigint,
    c_float4 real,
    c_float8 double precision,
    c_bool boolean,
    c_text text,
    c_varchar varchar(64),
    c_numeric numeric,
    c_date date,
    c_timestamp timestamp without time zone,
    c_timestamptz timestamp with time zone,
    c_uuid uuid,
    c_bytea bytea,
    c_json json,
    c_jsonb jsonb,
    c_int4_arr integer[],
    c_text_arr text[]
);

INSERT INTO public.tippet_type_coverage VALUES
    (
        1,
        7,
        42,
        9000000000,
        1.5,
        3.141592653589793,
        true,
        'hello',
        'world',
        12345.6789,
        DATE '2025-01-15',
        TIMESTAMP '2025-01-15 12:30:45.123456',
        TIMESTAMPTZ '2025-01-15 12:30:45.123456+00',
        UUID '550e8400-e29b-41d4-a716-446655440000',
        E'\\xdeadbeef'::bytea,
        '{"a":1}'::json,
        '{"b":[true,null]}'::jsonb,
        ARRAY[1, NULL, 3],
        ARRAY['x', NULL, 'z']
    ),
    (
        2,
        NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
        NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL
    );
