-- Rust toolchains a signed job script may name. Only Home writes; the broker reads a part by digest.
begin;
create table if not exists borrowed.toolchains (
    digest text primary key check(digest ~ '^[0-9a-f]{64}$'),
    version text not null check(version ~ '^[0-9]+[.][0-9]+[.][0-9]+$'),
    data bytea not null
);
-- Compressed already: parts are cut out without reading the whole value.
alter table borrowed.toolchains alter column data set storage external;
revoke all on borrowed.toolchains from public,citrus_borrowed;
create or replace function borrowed.toolchain_part(digest_in text,n int) returns bytea
language sql stable security definer set search_path=pg_catalog,pg_temp as $$
    select substring(data from 1+n*1048576 for 1048576)
    from borrowed.toolchains where digest=digest_in and n between 0 and 511
$$;
revoke all on function borrowed.toolchain_part(text,int) from public;
grant execute on function borrowed.toolchain_part(text,int) to citrus_borrowed;
commit;
