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
revoke execute on function borrowed.take_job(int,boolean,text) from public,citrus_borrowed;
commit;
