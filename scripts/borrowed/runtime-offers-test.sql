begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version,priority) values
 ('vm-test','test','abc','test','pin',40),('vm-release','test','abc','test','pin',50);
insert into citrus.jobs(run,check_name,requires) values
 ('vm-test','docs.portable','{}'),
 ('vm-test','docker.real','{docker}'),('vm-test','docker.ios','{docker,xcode}'),
 ('vm-release','docker.release','{docker}');
insert into borrowed.admissions values
 ('test','docs.portable','borrowed'),('test','docker.real','docker'),
 ('test','docker.ios','docker'),('test','docker.release','docker');
insert into borrowed.offers(run,check_name,pack,exe,vm_assets)
    select run,check_name,'pack','linux-pin',case when check_name like 'docker.%' then repeat('a',64) end
    from citrus.jobs where run like 'vm-%';
insert into borrowed.packs values('pack',0,'tree'),('linux-pin',0,'aarch64'),(repeat('a',64),0,'images');
set local role citrus_borrowed;
do $$
declare native jsonb;
declare docker jsonb;
begin
    native := borrowed.take_slot(8,2,0,false,'active');
    assert native->>'target'='docs.portable';
    assert borrowed.part(native->>'ticket',repeat('a',64),0) is null;
    assert borrowed.vm_available();
    assert borrowed.take_vm(8,'active') is null;
    assert borrowed.report_slot(native->>'ticket','pass',1);
    docker := borrowed.take_vm(8,'active');
    assert docker->>'target'='docker.real';
    assert borrowed.part(docker->>'ticket',repeat('a',64),0)='images'::bytea;
    assert borrowed.take_slot(8,2,0,false,'active') is null;
    assert borrowed.report_slot(docker->>'ticket','pass',2);
    assert not borrowed.vm_available();
    perform borrowed.vm_offline();
end $$;
reset role;
do $$
begin
    assert (select not 'docker'=any(labels) from citrus.agents where name='macbook');
    assert (select result='passed' from citrus.jobs where run='vm-test' and check_name='docker.real');
    assert (select state='queued' from citrus.jobs where run='vm-release' and check_name='docker.release');
    assert (select state='queued' from citrus.jobs where run='vm-test' and check_name='docker.ios');
end $$;
rollback;
