-- Additive migration after pool.sql. Home alone stages approved commits and
-- names. The borrowed login can fetch only its current ticket's two blobs.
begin;
create table if not exists borrowed.packs (
    digest text, part int, data bytea not null, primary key(digest,part)
);
create table if not exists borrowed.offers (
    run text, check_name text, pack text not null, exe text not null,
    primary key(run,check_name),
    foreign key(run,check_name) references citrus.jobs on delete cascade
);
-- Multiple slots share an agent heartbeat. A healthy sibling must not keep
-- an abandoned ticket alive. Legacy workers still use the one-lease API.
alter table borrowed.inputs add column if not exists worker_slot int;
alter table borrowed.inputs add column if not exists last_beat timestamptz;

create or replace function borrowed.expire_slots() returns void
language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare stale uuid;
begin
    for stale in select i.ticket from borrowed.inputs i join citrus.jobs j using(run,check_name)
        where j.agent='macbook' and j.state='claimed' and i.last_beat < now()-interval '45 seconds'
    loop
        perform borrowed.report(stale::text,'return',0);
    end loop;
end $$;
revoke all on function borrowed.expire_slots() from public,citrus_borrowed;

create or replace function borrowed.report_slot(token text, action text, elapsed real,
        cpus_in int default null, slots_in int default null)
returns boolean language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare ok boolean;
begin
    perform pg_advisory_xact_lock(74658);
    perform borrowed.expire_slots();
    ok:=borrowed.report(token,action,elapsed);
    if action='beat' and ok then
        update borrowed.inputs set last_beat=now() where ticket=token::uuid;
    end if;
    -- A drop can leave all remaining slots busy, with no poll to publish capacity.
    if ok and (cpus_in,slots_in) in ((0,0),(2,1),(4,1),(6,1),(8,1),(8,2),(13,1),(13,2),(13,3)) then
        update citrus.agents set share=cpus_in,budget=cpus_in,slots=slots_in where name='macbook';
    end if;
    update citrus.agents set running=(select count(*) from citrus.jobs
        where agent='macbook' and state='claimed') where name='macbook';
    return ok;
end $$;

create or replace function borrowed.take_slot(cpus_in int, slots_in int, lane int, web boolean, ver text)
returns jsonb language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare
    tags text[] := '{aarch64,mac,macos,builder,borrowed,rust}';
    job record;
    lease uuid := gen_random_uuid();
    busy int;
begin
    if cpus_in is null or cpus_in not in (0,2,4,6,8,13) or slots_in is null or lane is null
       or slots_in < (cpus_in>0)::int or slots_in > (case cpus_in
          when 13 then 3 when 8 then 2 when 0 then 0 else 1 end)
       or lane < -1 or (lane=-1 and slots_in>1) or lane >= greatest(1,slots_in) then return null; end if;
    if web then tags:=tags || '{web,node,pnpm}'::text[]; end if;
    if lane>=0 then tags:=array_append(tags,'postgres-native'); end if;
    perform pg_advisory_xact_lock(74658);
    perform borrowed.expire_slots();
    select count(*) into busy from citrus.jobs where agent='macbook' and state='claimed';
    if busy>0 and (slots_in<=1 or exists(
        select from citrus.jobs j left join borrowed.inputs i using(run,check_name)
        where j.agent='macbook' and j.state='claimed' and i.worker_slot is null
    )) then return null; end if;
    insert into citrus.agents(name,labels,cpus,share,budget,slots,version,running)
        values('macbook',tags,14,cpus_in,cpus_in,slots_in,ver,busy)
        on conflict(name) do update set labels=excluded.labels,cpus=excluded.cpus,share=cpus_in,
        budget=cpus_in,slots=excluded.slots,seen=now(),running=busy,version=ver;
    if busy>=slots_in or exists(
        select from citrus.jobs j join borrowed.inputs i using(run,check_name)
        where j.agent='macbook' and j.state='claimed' and i.worker_slot=lane
    ) then return null; end if;
    if not exists(select from citrus.agents where name='macbook' and state='ready') then return null; end if;
    select o.*,r.commit_sha,r.version,r.profile into job
      from borrowed.offers o join citrus.jobs j using(run,check_name)
      join citrus.runs r on r.id=j.run
      where j.state='queued' and r.state='open' and j.requires <@ tags
        and (web or j.check_name !~ '^web')
        and j.outputs='{}' and not exists(select from borrowed.inputs i
            where i.run=j.run and i.check_name=j.check_name)
      order by r.priority desc,r.created,j.check_name limit 1 for update of j skip locked;
    if not found then return null; end if;
    insert into borrowed.inputs(run,check_name,files,argv,ticket,worker_slot,last_beat)
        values(job.run,job.check_name,'{}','{native}',lease,
               case when lane>=0 then lane end,case when lane>=0 then now() end);
    update citrus.jobs set state='claimed', agent='macbook',claimed=now()
      where run=job.run and check_name=job.check_name;
    update citrus.agents set running=busy+1 where name='macbook';
    insert into citrus.events(run,agent,line) values(job.run,'macbook','CITRUS_RUNNING'),
      (job.run,'macbook','CITRUS_STAGE macbook runs '||job.check_name);
    return jsonb_build_object('ticket',lease,'pack',job.pack,'exe',job.exe,
        'head',job.commit_sha,'pin',job.version,'profile',job.profile,'target',job.check_name);
end $$;
create or replace function borrowed.take_native(cpus_in int, web boolean, ver text)
returns jsonb language sql security definer set search_path=pg_catalog,pg_temp as $$
    select borrowed.take_slot(cpus_in,(cpus_in>0)::int,-1,web,ver)
$$;
revoke all on function borrowed.take_slot(int,int,int,boolean,text),
    borrowed.report_slot(text,text,real,int,int) from public;
grant execute on function borrowed.take_slot(int,int,int,boolean,text),
    borrowed.report_slot(text,text,real,int,int) to citrus_borrowed;
create or replace function borrowed.part(token text, digest_in text, n int)
returns bytea language sql security definer set search_path=pg_catalog,pg_temp as $$
    select p.data from borrowed.inputs i join borrowed.offers o using(run,check_name)
      join citrus.jobs j using(run,check_name) join citrus.runs r on r.id=j.run
      join borrowed.packs p on p.digest in(o.pack,o.exe)
      where i.ticket=token::uuid and j.agent='macbook' and j.state='claimed'
        and r.state='open' and p.digest=digest_in and p.part=n
$$;
revoke all on function borrowed.take_native(int,boolean,text),borrowed.part(text,text,int) from public;
grant execute on function borrowed.take_native(int,boolean,text),borrowed.part(text,text,int) to citrus_borrowed;
commit;
