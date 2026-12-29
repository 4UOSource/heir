# Packages

| File | Purpose |
|---|---|
| `heir.spec` | RPM for CentOS Stream, RHEL and its relatives, Fedora |
| `make-srpm.sh` | source RPM of the current commit, with all libraries included |
| `make-deb.sh` | .deb around a static binary |
| `../.copr/Makefile` | lets COPR build straight from this repository |

## Build an RPM by hand

On the distribution that it is for, for example in a `centos:stream9` container:

```
dnf install make && make -f .copr/Makefile srpm outdir=dist
dnf install gcc rust
rpmbuild --rebuild dist/heir-*.src.rpm
```

## Publish in COPR

[COPR](https://copr.fedorainfracloud.org) builds packages and hosts them as a
repository, free of charge. This is the quickest way to `dnf install heir`.

1. Create an account at <https://accounts.fedoraproject.org> and sign in to COPR.
2. *New Project*: name `heir`, chroots `centos-stream-9-x86_64`,
   `centos-stream-10-x86_64`, the `epel` ones and the current Fedora releases.
   Add the `aarch64` ones for ARM.
3. *Packages*, *New package*, source type **SCM**: clone URL
   `https://github.com/partilian/heir.git`, spec file `packaging/heir.spec`,
   build method **make srpm**. Turn on the webhook rebuild if every push should
   be built.
4. *Rebuild*. When it is green, users run:

```
sudo dnf copr enable OWNER/heir
sudo dnf install heir
```

COPR signs the packages and builds them for every chosen system.

## Get into the official repositories

CentOS Stream and RHEL do not take new packages from outside. Their users get
additional software from EPEL, which is a part of Fedora:

1. Open a [package review](https://docs.fedoraproject.org/en-US/package-maintainers/Package_Review_Process/)
   for Fedora. A first package needs a sponsor, so expect weeks.
2. Fedora wants Rust libraries as packages of their own instead of the bundled
   copies used here. `rust2rpm` generates such a spec file.
3. After the approval, request an EPEL branch.

Debian has a similar process, starting with an
[ITP bug](https://www.debian.org/devel/wnpp/).

## New version

Change the version in `Cargo.toml` and in `heir.spec`, and add a `%changelog`
entry. `make-srpm.sh` refuses to run if the two versions differ.
