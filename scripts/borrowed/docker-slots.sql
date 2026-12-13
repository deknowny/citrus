-- Docker Desktop jobs in the broker's ordinary slots (13.12): at most the
-- agent's slot count in total, one job per slot, and a bounded output tail
-- for a returned or failed job.
begin;
create or replace function borrowed.take_docker(cpus_in int, ver text, lane int) returns jsonb
language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare
    checked record;
    lease uuid := gen_random_uuid();
    busy int;
begin
    if cpus_in is null or cpus_in not in (4,6,8,13) or lane is null or lane < 0 or lane > 1 then return null; end if;
    perform pg_advisory_xact_lock(74658);
    perform borrowed.expire_slots();
    select count(*) into busy from citrus.jobs where agent='macbook' and state='claimed';
    if busy >= coalesce((select slots from citrus.agents where name='macbook' and state='ready'), 0) then return null; end if;
    if exists(select from citrus.jobs j join borrowed.inputs i using(run,check_name)
              where j.agent='macbook' and j.state='claimed' and i.worker_slot=lane) then return null; end if;
    select o.*,r.commit_sha,r.version,r.profile,r.image,
           regexp_replace(regexp_replace(r.repo,'^.*/',''),'[.]git$','') as repo_key into checked
      from borrowed.offers o join citrus.jobs j using(run,check_name)
      join citrus.runs r on r.id=j.run
      join borrowed.admissions x on x.repo=r.repo and x.check_name=j.check_name and x.label='docker'
      where o.vm_assets is not null and j.state='queued' and r.state='open'
        and r.priority<50 and r.priority<>20 and j.outputs='{}'
        and ('docker'=any(j.requires) or r.image is not null)
        and j.requires <@ '{aarch64,builder,borrowed,docker}'::text[]
        and not exists(select from borrowed.inputs i where i.run=j.run and i.check_name=j.check_name)
      order by r.priority desc,r.created,j.check_name limit 1 for update of j skip locked;
    if not found then return null; end if;
    insert into borrowed.inputs(run,check_name,files,argv,ticket,worker_slot,last_beat,vm)
        values(checked.run,checked.check_name,'{}','{vm}',lease,lane,now(),true);
    update citrus.jobs set state='claimed', agent='macbook',claimed=now()
      where run=checked.run and check_name=checked.check_name;
    update citrus.agents set labels=array(select distinct unnest(labels||'{docker}'::text[])),
        running=busy+1, seen=now(), version=ver where name='macbook';
    insert into citrus.events(run,agent,line) values(checked.run,'macbook','CITRUS_RUNNING'),
      (checked.run,'macbook','CITRUS_STAGE macbook runs '||checked.check_name||' on Docker Desktop');
    return jsonb_build_object('ticket',lease,'pack',checked.pack,'exe',checked.exe,
        'assets',checked.vm_assets,'head',checked.commit_sha,'pin',checked.version,
        'profile',checked.profile,'target',checked.check_name,
        'image',checked.image,'repo',checked.repo_key);
end $$;

create or replace function borrowed.docker_offline() returns void
language sql security definer set search_path=pg_catalog,pg_temp as $$
    update citrus.agents set labels=array_remove(labels,'docker') where name='macbook'
      and not exists(select from citrus.jobs j join borrowed.inputs i using(run,check_name)
                     where j.agent='macbook' and j.state='claimed' and i.vm)
$$;

create table if not exists borrowed.job_logs (
    at timestamptz not null default now(),
    run text not null,
    check_name text not null,
    tail text not null check (length(tail) <= 4096)
);
revoke all on borrowed.job_logs from public, citrus_borrowed;

create or replace function borrowed.job_log(token text, tail_in text) returns void
language sql security definer set search_path=pg_catalog,pg_temp as $$
    insert into borrowed.job_logs(run,check_name,tail)
    select i.run,i.check_name,
           left(regexp_replace(coalesce(tail_in,''),'[^[:print:][:space:]]','','g'),4096)
    from borrowed.inputs i join citrus.jobs j using(run,check_name)
    where i.ticket=token::uuid and i.vm and j.agent='macbook' and j.state='claimed'
$$;

revoke all on function borrowed.take_docker(int,text,int),borrowed.docker_offline(),borrowed.job_log(text,text) from public;
grant execute on function borrowed.take_docker(int,text,int),borrowed.docker_offline(),borrowed.job_log(text,text) to citrus_borrowed;
commit;
