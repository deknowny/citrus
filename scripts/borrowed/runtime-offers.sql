-- A Docker offer is explicitly reviewed by Home, carries a Linux pin
-- and a signed guest asset archive, and cannot share its allocation.
begin;
alter table borrowed.offers add column if not exists vm_assets text check (vm_assets ~ '^[0-9a-f]{64}$');
alter table borrowed.inputs add column if not exists vm boolean not null default false;

create or replace function borrowed.vm_available() returns boolean
language sql stable security definer set search_path=pg_catalog,pg_temp as $$
    select exists (
        select from borrowed.offers o join citrus.jobs j using(run,check_name)
        join citrus.runs r on r.id=j.run
        join borrowed.admissions x on x.repo=r.repo and x.check_name=j.check_name and x.label='docker'
        where o.vm_assets is not null and j.state='queued' and r.state='open'
          and r.priority<50 and r.priority<>20 and j.outputs='{}'
          and ('docker'=any(j.requires) or r.image is not null)
          and j.requires <@ '{aarch64,builder,borrowed,docker}'::text[]
          and not exists(select from borrowed.inputs i where i.run=j.run and i.check_name=j.check_name)
    )
$$;

create or replace function borrowed.take_vm(cpus_in int, ver text) returns jsonb
language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare
    checked record;
    lease uuid := gen_random_uuid();
    tags text[] := '{aarch64,mac,macos,builder,borrowed,docker}';
begin
    if cpus_in is null or cpus_in not in (4,6,8,13) then return null; end if;
    perform pg_advisory_xact_lock(74658);
    perform borrowed.expire_slots();
    if exists(select from citrus.jobs where agent='macbook' and state='claimed') then return null; end if;
    if not exists(select from citrus.agents where name='macbook' and state='ready') then return null; end if;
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
        values(checked.run,checked.check_name,'{}','{vm}',lease,0,now(),true);
    update citrus.jobs set state='claimed', agent='macbook',claimed=now()
      where run=checked.run and check_name=checked.check_name;
    update citrus.agents set labels=tags,share=cpus_in,budget=cpus_in,slots=1,running=1,
        seen=now(),version=ver where name='macbook';
    insert into citrus.events(run,agent,line) values(checked.run,'macbook','CITRUS_RUNNING'),
      (checked.run,'macbook','CITRUS_STAGE macbook runs '||checked.check_name||' on Docker Desktop');
    return jsonb_build_object('ticket',lease,'pack',checked.pack,'exe',checked.exe,
        'assets',checked.vm_assets,'head',checked.commit_sha,'pin',checked.version,
        'profile',checked.profile,'target',checked.check_name,
        'image',checked.image,'repo',checked.repo_key);
end $$;

create or replace function borrowed.vm_offline() returns void
language sql security definer set search_path=pg_catalog,pg_temp as $$
    update citrus.agents set labels=array_remove(labels,'docker') where name='macbook'
$$;
create or replace function borrowed.part(token text, digest_in text, n int)
returns bytea language sql security definer set search_path=pg_catalog,pg_temp as $$
    select p.data from borrowed.inputs i join borrowed.offers o using(run,check_name)
      join citrus.jobs j using(run,check_name) join citrus.runs r on r.id=j.run
      join borrowed.packs p on p.digest in(o.pack,o.exe,o.base,case when i.vm then o.vm_assets end)
      where i.ticket=token::uuid and j.agent='macbook' and j.state='claimed'
        and r.state='open' and p.digest=digest_in and p.part=n
$$;
revoke all on function borrowed.vm_available(),borrowed.take_vm(int,text),borrowed.vm_offline() from public;
grant execute on function borrowed.vm_available(),borrowed.take_vm(int,text),borrowed.vm_offline() to citrus_borrowed;
commit;
