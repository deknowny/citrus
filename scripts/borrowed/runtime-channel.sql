-- Home publishes a signed runtime separately from the macOS worker.
-- Staging a generation leaves the active generation readable.
begin;
create table if not exists borrowed.runtime_releases (
    generation bigint primary key check (generation>0),
    manifest bytea not null check (octet_length(manifest) between 1 and 4096),
    signature bytea not null check (octet_length(signature) between 1 and 1024)
);
create table if not exists borrowed.runtime_head (
    singleton boolean primary key default true check(singleton),
    generation bigint not null references borrowed.runtime_releases
);
create table if not exists borrowed.runtime_parts (
    generation bigint references borrowed.runtime_releases on delete cascade,
    name text check (name in
        ('limactl','lima-guestagent','ubuntu.img','docker-engine.tgz','docker-compose','hello.tar')),
    part int check (part between 0 and 1535),
    data bytea not null check (octet_length(data) between 1 and 1048576),
    primary key(generation,name,part)
);
revoke all on borrowed.runtime_releases,borrowed.runtime_head,borrowed.runtime_parts
    from public,citrus_borrowed;
create or replace function borrowed.runtime_info()
returns table(generation bigint,manifest bytea,signature bytea)
language sql stable security definer set search_path=pg_catalog,pg_temp as $$
    select r.generation,r.manifest,r.signature
    from borrowed.runtime_head h join borrowed.runtime_releases r using(generation)
$$;
create or replace function borrowed.runtime_part(g bigint,n text,p int)
returns bytea language sql stable security definer set search_path=pg_catalog,pg_temp as $$
    select data from borrowed.runtime_parts c join borrowed.runtime_head h using(generation)
    where c.generation=g and c.name=n and c.part=p
$$;
revoke all on function borrowed.runtime_info(),borrowed.runtime_part(bigint,text,int) from public;
grant execute on function borrowed.runtime_info(),borrowed.runtime_part(bigint,text,int) to citrus_borrowed;
commit;
