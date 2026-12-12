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
create or replace function borrowed.take_native(cpus_in int, web boolean, ver text)
returns jsonb language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare
    tags text[] := '{aarch64,mac,macos,builder,borrowed,rust}';
    job record;
    lease uuid := gen_random_uuid();
begin
    if cpus_in is null or cpus_in not in (0,2,4,6,8,13) then return null; end if;
    if web then tags:=array_append(tags,'web'); end if;
    perform pg_advisory_xact_lock(74658);
    if exists(select from citrus.jobs where agent='macbook' and state='claimed') then return null; end if;
    insert into citrus.agents(name,labels,cpus,share,budget,slots,version)
        values('macbook',tags,14,cpus_in,cpus_in,(cpus_in>0)::int,ver)
        on conflict(name) do update set labels=excluded.labels,cpus=excluded.cpus,share=cpus_in,
        budget=cpus_in,slots=excluded.slots,seen=now(),running=0,version=ver;
    -- A registered agent may be ineligible for work. Never issue it a lease.
    if cpus_in=0 then return null; end if;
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
    insert into borrowed.inputs values(job.run,job.check_name,'{}','{native}',lease);
    update citrus.jobs set state='claimed', agent='macbook',claimed=now()
      where run=job.run and check_name=job.check_name;
    update citrus.agents set running=1 where name='macbook';
    insert into citrus.events(run,agent,line) values(job.run,'macbook','CITRUS_RUNNING'),
      (job.run,'macbook','CITRUS_STAGE macbook runs '||job.check_name);
    return jsonb_build_object('ticket',lease,'pack',job.pack,'exe',job.exe,
        'head',job.commit_sha,'pin',job.version,'profile',job.profile,'target',job.check_name);
end $$;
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
