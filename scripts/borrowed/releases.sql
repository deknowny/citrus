-- Only Home can advance this channel. A worker can read exactly its head.
begin;
create table if not exists borrowed.channel (
    singleton boolean primary key default true check(singleton),
    generation bigint not null check(generation>0),
    build text not null check(build ~ '^[0-9a-f]{40}$'),
    manifest bytea not null check(octet_length(manifest)<2048),
    signature bytea not null check(octet_length(signature)<1024),
    probe bytea not null check(octet_length(probe)<1048576),
    settings bytea not null check(octet_length(settings)<2048),
    script bytea not null check(octet_length(script)<1048576)
);
revoke all on borrowed.channel from public,citrus_borrowed;
create or replace function borrowed.generation() returns bigint language sql stable
security definer set search_path=pg_catalog,pg_temp as $$
    select coalesce(max(generation),0) from borrowed.channel
$$;
create or replace function borrowed.release_info()
returns table(generation bigint,build text,manifest bytea,signature bytea,probe bytea,settings bytea,script bytea)
language sql stable security definer set search_path=pg_catalog,pg_temp as $$
    select generation,build,manifest,signature,probe,settings,script from borrowed.channel
$$;
create or replace function borrowed.release_part(g bigint,n int) returns bytea
language sql stable security definer set search_path=pg_catalog,pg_temp as $$
    select substring(b.data from 1+n*1048576 for 1048576)
    from borrowed.channel c join citrus.binaries b on b.commit_sha=c.build
    where c.generation=g and b.platform='macos-aarch64' and n between 0 and 127
$$;
revoke all on function borrowed.generation(),borrowed.release_info(),borrowed.release_part(bigint,int) from public;
grant execute on function borrowed.generation(),borrowed.release_info(),borrowed.release_part(bigint,int) to citrus_borrowed;
commit;
