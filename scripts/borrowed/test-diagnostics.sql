-- Install diagnostics.sql in an isolated pool database before running.
begin;
insert into borrowed.runtime_releases values (1,'manifest','signature');
insert into borrowed.runtime_head values (true,1);
insert into citrus.runs(id,repo,commit_sha,ref_name,version)
values ('test-diagnostics','local:diagnostics',repeat('a',40),'test',repeat('b',40));
insert into citrus.jobs(run,check_name) values ('test-diagnostics','docs.fixture');
insert into borrowed.admissions values ('local:diagnostics','docs.fixture','borrowed');
insert into borrowed.offers values ('test-diagnostics','docs.fixture',repeat('c',64),repeat('d',64));

set local role citrus_borrowed;
do $$
declare ticket text;
begin
    perform borrowed.runtime_diagnostic(1,'readiness','vz-error');
    perform borrowed.runtime_diagnostic(1,'readiness','vz-error');
    perform borrowed.runtime_diagnostic(1,'readiness','/Users/owner/.ssh/key');
    perform borrowed.runtime_diagnostic(2,'readiness','vz-error');
    perform borrowed.runtime_diagnostic(1,null,'failed');
    assert not has_table_privilege('borrowed.runtime_diagnostics','select');
    assert not has_table_privilege('borrowed.job_diagnostics','insert');
    ticket:=borrowed.take_slot(4,1,0,false,'fixture')->>'ticket';
    assert ticket is not null;
    perform borrowed.job_diagnostic(ticket,'executor','return');
    perform borrowed.job_diagnostic(ticket,'executor','return');
    perform borrowed.job_diagnostic(gen_random_uuid()::text,'executor','pass');
    perform borrowed.job_diagnostic(ticket,'prepare','secret-token');
    perform borrowed.job_diagnostic(ticket,'executor',null);
    assert borrowed.report_slot(ticket,'return',1);
    perform borrowed.job_diagnostic(ticket,'executor','fail');
end $$;
reset role;
do $$
begin
    assert (select count(*)=1 and min(code)='vz-error' from borrowed.runtime_diagnostics);
    assert (select count(*)=1 and min(code)='return' from borrowed.job_diagnostics);
end $$;
rollback;
