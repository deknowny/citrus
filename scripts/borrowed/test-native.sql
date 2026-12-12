-- On an isolated pool after pool.sql and native.sql.
begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version) values
 ('test-native','test','abc','test','pin');
insert into citrus.jobs(run,check_name,requires) values
 ('test-native','docker','{docker}'),('test-native','web.unit','{web}'),
 ('test-native','docs.links','{}');
insert into borrowed.packs values ('tree',0,'pack'),('pin',0,'executable'),('foreign',0,'private');
insert into borrowed.offers select run,check_name,'tree','pin' from citrus.jobs where run='test-native';
set local role citrus_borrowed;
do $$
declare j jsonb; t text;
begin
    assert borrowed.take_native(0,true,'standby') is null;
    assert borrowed.take_native(9,true,'v') is null;
    assert borrowed.take_native(3,true,'v') is null;
    j:=borrowed.take_native(4,false,'v');
    assert j->>'target'='docs.links';
    t:=j->>'ticket';
    assert borrowed.part(t,'tree',0)='pack'::bytea;
    assert borrowed.part(t,'foreign',0) is null;
    assert borrowed.take_native(8,true,'v') is null;
    assert borrowed.take_native(0,true,'standby') is null;
    assert borrowed.report(t,'return',1);
    assert borrowed.part(t,'tree',0) is null;
    assert borrowed.take_native(8,false,'v') is null;
    j:=borrowed.take_native(13,true,'v');
    assert j->>'target'='web.unit';
    assert borrowed.report(j->>'ticket','pass',1);
end $$;
reset role;
do $$
begin
    assert exists(select from citrus.jobs where run='test-native' and check_name='docs.links'
                  and state='queued' and agent is null);
end $$;
rollback;
