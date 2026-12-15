#!/usr/bin/perl
use strict;
use warnings;
use Digest::SHA qw(sha256_hex);
use Fcntl qw(O_RDONLY O_NOFOLLOW O_NONBLOCK :mode);
use File::Path qw(remove_tree);
use File::Temp qw(tempdir);
use IO::Socket::INET;
use IO::Socket::UNIX;
use POSIX qw(WNOHANG);
use Socket qw(SOCK_STREAM);

my $root = '/Library/CitrusDocker';
my $program = "$root/managed";
my $inbox = "$root/inbox";
my $active = "$root/active";
my $key = '/Library/CitrusBorrowed/release.pem';
my $endpoint = 'http://100.65.131.113:18080';
my $limit = 64 * 1024 * 1024;
my ($owner_uid, $worker_uid);
sub load_accounts {
    my $owner = read_file("$root/owner", 128);
    $owner =~ s/\n\z//;
    die "invalid relay owner\n" unless $owner =~ /\A[a-zA-Z0-9._-]+\z/;
    $owner_uid = getpwnam($owner);
    $worker_uid = getpwnam('citrus');
    die "missing separate relay accounts\n"
        unless $owner_uid && $worker_uid && $owner_uid != $worker_uid;
}

sub read_file {
    my ($path, $max) = @_;
    sysopen(my $input, $path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK) or die "$path: $!\n";
    my @meta = stat($input);
    die "invalid file: $path\n" unless @meta && S_ISREG($meta[2]) && $meta[7] <= $max;
    my $data = '';
    while (length $data <= $max) {
        my $n = sysread($input, $data, 64 * 1024, length $data);
        die "read $path: $!\n" unless defined $n;
        return $data unless $n;
    }
    die "oversized file: $path\n";
}

sub put_file {
    my ($path, $data) = @_;
    open(my $file, '>:raw', $path) or die "$path: $!\n";
    print {$file} $data or die "write $path: $!\n";
    close($file) or die "close $path: $!\n";
}

sub verify {
    my ($path, $dir) = @_;
    my ($manifest, $signature, $bytes) = split /\n/, read_file($path, $limit), 3;
    die "invalid relay manifest\n" unless defined($bytes)
        && $manifest =~ /\ACITRUS_RELAY_V1 ([1-9][0-9]{0,15}) ([0-9a-f]{40}) ([0-9a-f]{64})\z/;
    my ($generation, $commit, $digest) = ($1, $2, $3);
    die "invalid relay signature encoding\n" unless $signature =~ /\A(?:[0-9a-f]{2}){8,512}\z/;
    put_file("$dir/manifest", "$manifest\n");
    put_file("$dir/signature", pack('H*', $signature));
    system('/usr/bin/openssl', 'dgst', '-sha256', '-verify', $key, '-signature',
        "$dir/signature", "$dir/manifest") == 0 or die "invalid relay signature\n";
    die "invalid relay digest\n" unless sha256_hex($bytes) eq $digest;
    put_file("$dir/citrus-relay", $bytes);
    chmod 0500, "$dir/citrus-relay" or die "chmod relay: $!\n";
    system('/usr/bin/codesign', '--verify', '--strict', "$dir/citrus-relay") == 0
        or die "invalid relay code signature\n";
    return ($generation, $commit, "$dir/citrus-relay");
}

sub fetch {
    die "updater must run as citrus\n" unless $< == $worker_uid;
    my $dir = tempdir('.fetch.XXXXXXXX', DIR => $inbox, CLEANUP => 1);
    my $package = "$dir/candidate";
    # Transport supplies bytes only; the manifest is verified here and again by the launcher.
    return unless system('/usr/bin/curl', '-q', '--noproxy', '*', '--fail', '--silent',
        '--show-error', '--remote-time', '--connect-timeout', '5', '--max-time', '45', '--max-filesize',
        $limit, '--time-cond', "$inbox/candidate", '--output', $package,
        "$endpoint/relay-update/candidate") == 0;
    return unless -s $package;
    verify($package, $dir);
    chmod 0644, $package or die "chmod candidate: $!\n";
    rename $package, "$inbox/candidate" or die "activate inbox candidate: $!\n";
}

sub socket_ready {
    my ($child) = @_;
    for (1 .. 40) {
        return 0 if waitpid($child, WNOHANG) == $child;
        my $socket = IO::Socket::UNIX->new(Type => SOCK_STREAM, Peer => "$root/run/docker.sock");
        my $tcp = IO::Socket::INET->new(PeerAddr => '127.0.0.1', PeerPort => 59228, Timeout => 1);
        return 1 if $socket && $tcp;
        select undef, undef, undef, 0.25;
    }
    return 0;
}

my $child;
sub stop_relay {
    return unless $child;
    if (waitpid($child, WNOHANG) == 0) {
        kill 'TERM', $child;
        waitpid($child, 0);
    }
    undef $child;
}

sub launch {
    my ($version) = @_;
    my $socket = "$root/run/docker.sock";
    my @old = lstat($socket);
    if (@old) {
        die "unexpected relay socket path\n" unless S_ISSOCK($old[2]) && $old[4] == $<;
        unlink $socket or die "remove stale relay socket: $!\n";
    }
    $child = fork();
    die "cannot fork relay: $!\n" unless defined $child;
    if ($child == 0) {
        exec {$version} $version or POSIX::_exit(127);
    }
    return 1 if socket_ready($child);
    stop_relay();
    return 0;
}

sub run {
    return unless $< == $owner_uid;
    my $seed_dir = tempdir('.seed.XXXXXXXX', DIR => $active, CLEANUP => 1);
    my ($minimum, $commit, $binary) = verify("$program/seed", $seed_dir);
    my $last = $minimum;
    my $stored = "$active/current";
    my $stored_dir = tempdir('.current.XXXXXXXX', DIR => $active, CLEANUP => 1);
    if (-f $stored) {
        my @current = eval { verify($stored, $stored_dir) };
        if (@current && $current[0] >= $minimum) {
            ($last, $commit, $binary) = @current;
        }
    }
    local $SIG{TERM} = local $SIG{INT} = sub { stop_relay(); exit 0 };
    launch($binary) or die "relay did not start\n";
    print STDERR "Citrus relay active generation=$last commit=$commit\n";
    my $attempted = $last;
    my $candidate_identity;
    my $running_dir;
    while (1) {
        sleep 10;
        die "relay stopped\n" if waitpid($child, WNOHANG) == $child;
        next unless -f "$inbox/candidate";
        my @slots = glob('/private/tmp/citrus-docker.slot*');
        next if @slots;
        my @meta = stat("$inbox/candidate");
        next unless @meta;
        my $identity = join(':', @meta[0, 1, 7, 9]);
        next if defined($candidate_identity) && $identity eq $candidate_identity;
        my $dir = tempdir('.next.XXXXXXXX', DIR => $active, CLEANUP => 0);
        my $next = "$dir/candidate";
        my @release = eval {
            put_file($next, read_file("$inbox/candidate", $limit));
            verify($next, $dir);
        };
        $candidate_identity = $identity;
        if (@release && $release[0] > $attempted) {
            $attempted = $release[0];
            stop_relay();
            if (launch($release[2]) && rename($next, $stored)) {
                ($last, $commit) = @release;
                print STDERR "Citrus relay active generation=$last commit=$commit\n";
                remove_tree($running_dir) if defined $running_dir;
                $running_dir = $dir;
                $binary = $release[2];
                unlink "$dir/manifest", "$dir/signature";
                next;
            }
            stop_relay();
            print STDERR "Citrus relay rolled back generation=$attempted\n";
            launch($binary) or die "relay rollback failed\n";
        } elsif ($@) {
            print STDERR "Citrus relay ignored candidate: $@";
        }
        unlink $next, "$dir/citrus-relay", "$dir/manifest", "$dir/signature";
        rmdir $dir;
    }
}

umask 0077;
if (@ARGV == 3 && $ARGV[0] eq '--verify') {
    $key = $ARGV[2];
    my $dir = tempdir('citrus-relay-verify.XXXXXXXX', TMPDIR => 1, CLEANUP => 1);
    my ($generation, $commit) = verify($ARGV[1], $dir);
    print "Citrus relay verified generation=$generation commit=$commit\n";
} elsif (@ARGV == 1 && $ARGV[0] eq '--fetch') {
    load_accounts();
    fetch();
} elsif (!@ARGV) {
    load_accounts();
    run();
} else {
    die "invalid relay invocation\n";
}
