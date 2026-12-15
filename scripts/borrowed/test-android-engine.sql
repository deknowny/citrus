-- Run against an isolated pool after native.sql, runtime-offers.sql, docker-slots.sql and android.sql.
begin;
insert into citrus.runs(id,repo,commit_sha,ref_name,version,priority)
    values ('engine-test','local:garvis-android-engine','abc','test','pin',40);
insert into citrus.jobs(run,check_name,requires) values ('engine-test','android-engine','{borrowed,android}');
insert into borrowed.admissions values ('local:garvis-android-engine','android-engine','android');
insert into borrowed.offers(run,check_name,pack,exe) values ('engine-test','android-engine','pack','exe');
set local role citrus_borrowed;
do $$
declare
    t text;
    elf bytea := decode('7f454c460201010000000000000000000300b700'||repeat('00',44),'hex');
begin
    assert borrowed.take_slot(8,2,0,false,'old',true,true) is null;
    assert borrowed.take_slot(8,2,0,false,'engine-capable',true,false,true) is null;
    t:=borrowed.take_slot(8,2,0,false,'engine-capable',true,true,true)->>'ticket';
    assert t is not null;
    assert not borrowed.finish_android_engine(t,1,'bad');
    assert not borrowed.finish_artifact(t,1,decode('504b0304'||repeat('00',32),'hex'));
    assert borrowed.finish_android_engine(t,1,elf);
    assert not borrowed.finish_android_engine(t,1,elf);
end $$;
reset role;
do $$
begin
    assert exists(select from borrowed.android_engines where run='engine-test' and sha256=encode(sha256(library),'hex'));
    assert exists(select from citrus.jobs where run='engine-test' and agent='macbook' and result='passed');
end $$;
rollback;
