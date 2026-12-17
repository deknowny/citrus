-- Install before native.sql. Admissions are granted by the pool administrator.
begin;
create table if not exists borrowed.admissions (
    repo text not null,
    check_name text not null,
    label text not null,
    primary key(repo,check_name)
);
create table if not exists borrowed.unreliable (
    run text not null,
    check_name text not null,
    ticket uuid not null,
    agent text not null,
    seconds real not null,
    at timestamptz not null default now(),
    retry_on_home boolean not null,
    primary key(run,check_name),
    foreign key(run,check_name) references citrus.jobs on delete cascade
);
revoke all on borrowed.admissions,borrowed.unreliable from public,citrus_borrowed;

-- Already-running normal agents keep their labels in memory. Fence
-- reassignment in the database even while those agents run older clients.
create or replace function borrowed.fence_home_retry()
returns trigger language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
begin
    if old.state='queued' and new.state='claimed' and new.agent is distinct from 'machome'
       and exists(select from borrowed.unreliable u where u.run=new.run
           and u.check_name=new.check_name and u.retry_on_home) then
        return null;
    end if;
    return new;
end $$;
revoke all on function borrowed.fence_home_retry() from public,citrus_borrowed;
drop trigger if exists borrowed_fence_home_retry on citrus.jobs;
create trigger borrowed_fence_home_retry before update of state on citrus.jobs
    for each row execute function borrowed.fence_home_retry();

-- A MacBook failure alone does not revoke its admission: the job retries on
-- machome first. Only a machome PASS of the same run and check proves the
-- failure was the MacBook's; a machome FAIL is the check's own.
-- 17.12: one such pair revoked the admission for good, and a single branch with a
-- dependency the offline MacBook lacked (or a MacBook-side fault) emptied the list,
-- leaving the MacBook idle beside a full queue. A pair is now a strike; the admission
-- goes after three strikes of different runs within seven days.
create table if not exists borrowed.strikes (
    repo text not null,
    check_name text not null,
    run text not null,
    at timestamptz not null default now(),
    primary key(repo,check_name,run)
);
revoke all on borrowed.strikes from public,citrus_borrowed;
create or replace function borrowed.revoke_on_home_pass()
returns trigger language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare
    origin text;
    n int;
begin
    if not exists(select from borrowed.unreliable u where u.run=new.run
                  and u.check_name=new.check_name and u.retry_on_home) then
        return null;
    end if;
    select repo into origin from citrus.runs where id=new.run;
    insert into borrowed.strikes(repo,check_name,run) values(origin,new.check_name,new.run)
        on conflict do nothing;
    select count(*) into n from borrowed.strikes
        where repo=origin and check_name=new.check_name and at>now()-interval '7 days';
    if n<3 then
        insert into citrus.events(run,agent,line) values(new.run,'machome',
            'CITRUS_STAGE '||new.check_name||': machome passed after a MacBook failure; strike '||n||'/3, MacBook admission kept');
        return null;
    end if;
    delete from borrowed.admissions where repo=origin and check_name=new.check_name;
    update citrus.jobs j set requires=p.original from borrowed.preference p
        join citrus.runs r on r.id=p.run
        where j.run=p.run and j.check_name=p.check_name and r.repo=origin
          and j.check_name=new.check_name and j.state='queued'
          and j.requires=array_append(p.original,'borrowed');
    insert into citrus.events(run,agent,line) values(new.run,'machome',
        'CITRUS_STAGE '||new.check_name||': machome passed after a MacBook failure; MacBook admission revoked');
    return null;
end $$;
revoke all on function borrowed.revoke_on_home_pass() from public,citrus_borrowed;
drop trigger if exists borrowed_revoke_on_home_pass on citrus.jobs;
create trigger borrowed_revoke_on_home_pass after update of state on citrus.jobs
    for each row when (new.state='done' and new.result='passed' and new.agent='machome'
        and old.state is distinct from 'done')
    execute function borrowed.revoke_on_home_pass();
revoke execute on function borrowed.take_job(int,boolean,text) from public,citrus_borrowed;
commit;
