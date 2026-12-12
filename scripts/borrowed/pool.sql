-- Optional extension to a v12 pool. Run once as its administrator.
-- Supply a separate SCRAM credential outside this transaction.
begin;
create role citrus_borrowed login nosuperuser nocreatedb nocreaterole noinherit
    noreplication nobypassrls connection limit 3;
alter role citrus_borrowed set statement_timeout='5s';
alter role citrus_borrowed set idle_in_transaction_session_timeout='10s';
create schema borrowed;
revoke all on schema borrowed from public;
grant usage on schema borrowed to citrus_borrowed;
-- Explicitly exported CAS entries only. Never grant the laptop pg_read_server_files.
create table borrowed.results (key text primary key, manifest bytea not null);
create table borrowed.blobs (digest text primary key, data bytea not null);
grant select on borrowed.results, borrowed.blobs to citrus_borrowed;

-- Home approves a repository, check, exact command and snapshot paths together.
create table borrowed.policy (
    repo text, target text, argv text[] not null, paths text[] not null,
    primary key(repo,target)
);
create table borrowed.inputs (
    run text, check_name text, files jsonb not null, argv text[] not null, ticket uuid,
    primary key(run, check_name),
    foreign key(run,check_name) references citrus.jobs on delete cascade
);
create function borrowed.take_job(p_cpus int, p_full boolean, p_version text)
returns jsonb language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare
    a constant text := 'macbook';
    tags text[] := '{aarch64,mac,macos,builder,borrowed,rust}';
    job record;
    lease uuid := gen_random_uuid();
begin
    if p_cpus < 2 or p_cpus > 128 then return null; end if;
    if p_cpus > (case when p_full then 13 else 8 end) then return null; end if;
    perform pg_advisory_xact_lock(74658);
    -- A reconnect must never refresh an old lease. Let the normal stale reaper win.
    if exists (select from citrus.jobs where state='claimed' and agent=a)
        then return null; end if;
    insert into citrus.agents(name,labels,cpus,share,budget,slots,version)
        values(a,tags,p_cpus,p_cpus,p_cpus,1,p_version)
        on conflict(name) do update set labels=excluded.labels, cpus=p_cpus,
            share=p_cpus,budget=p_cpus,seen=now(),running=0,version=p_version;
    if not exists (select from citrus.agents where name=a and state='ready')
        then return null; end if;
    select j.run,j.check_name,i.files,p.argv into job
      from citrus.jobs j join citrus.runs r on r.id=j.run
      join borrowed.inputs i using(run,check_name)
      join borrowed.policy p on p.repo=r.repo and p.target=j.check_name and p.argv=i.argv
      where j.state='queued' and r.state='open' and j.requires <@ tags
        and p.argv='{cargo,check,--locked,--bins}' and p.target='rust-check'
        and r.priority in (0,10,40) and r.prepare='{}' and r.build_locks='{}'
        and j.outputs='{}' and r.created < now()-interval '5 seconds'
        and i.ticket is null
      order by r.priority desc,r.created limit 1 for update of j skip locked;
    if not found then return null; end if;
    update borrowed.inputs set ticket=lease where run=job.run and check_name=job.check_name;
    update citrus.jobs set state='claimed', agent=a,claimed=now()
      where run=job.run and check_name=job.check_name;
    update citrus.agents set running=1 where name=a;
    insert into citrus.events(run,agent,line) values(job.run,a,'CITRUS_RUNNING');
    return jsonb_build_object('ticket',lease,'files',job.files,'argv',job.argv);
end $$;

create or replace function borrowed.report(token text, action text, elapsed real)
returns boolean language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare
    a constant text := 'macbook';
    job record;
begin
    select j.run,j.check_name,r.state into job from citrus.jobs j
      join borrowed.inputs i using(run,check_name) join citrus.runs r on r.id=j.run
      where i.ticket=token::uuid and j.agent=a and j.state='claimed'
      for update of j;
    if not found then return false; end if;
    if action='beat' then
        if job.state <> 'open' then return false; end if;
        update citrus.agents set seen=now() where name=a and seen>now()-interval '45 seconds';
        return found;
    end if;
    if job.state <> 'open' then
        update citrus.jobs set state='done',result='cancelled',finished=now()
          where run=job.run and check_name=job.check_name;
    elsif action in ('pass','fail') and elapsed between 0 and 900 and exists
        (select from citrus.agents where name=a and seen>now()-interval '45 seconds') then
        update citrus.jobs set state='done',result=case action when 'pass' then 'passed' else 'failed' end,
            finished=now(),seconds=elapsed
          where run=job.run and check_name=job.check_name;
        insert into citrus.events(run,agent,line) values(job.run,a,
          'CITRUS_TARGET target='||job.check_name||' status='||upper(action)||' seconds='||elapsed);
    else
        -- Give Home the retry, including when a tool is missing on the laptop.
        update citrus.jobs set state='queued',claimed=null,agent=null
          where run=job.run and check_name=job.check_name;
        insert into citrus.events(run,agent,line) values(job.run,a,
          'CITRUS_STAGE borrowed agent returned '||job.check_name||' to queue');
        perform pg_notify('citrus_jobs',job.run);
    end if;
    update citrus.agents set running=0,seen=now() where name=a;
    perform pg_notify('citrus_events',job.run);
    return true;
end $$;
revoke all on all functions in schema borrowed from public;
grant execute on all functions in schema borrowed to citrus_borrowed;
commit;
