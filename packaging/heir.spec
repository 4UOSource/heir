# The binary is stripped by Cargo, so there is nothing to put into debuginfo.
%global debug_package %{nil}

Name:           heir
Version:        0.3.1
Release:        1%{?dist}
Summary:        Keeps a virtual IP on a healthy node, and can explain why it is there

# heir itself is GPL-2.0-or-later, the rest covers the libraries linked into it
License:        GPL-2.0-or-later AND MIT AND (MIT OR Apache-2.0) AND (Unlicense OR MIT)
URL:            https://github.com/partilian/heir
Source0:        %{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.gz

ExclusiveArch:  %{rust_arches}
BuildRequires:  cargo
BuildRequires:  gcc
BuildRequires:  rust >= 1.88
BuildRequires:  rust-srpm-macros
BuildRequires:  systemd-rpm-macros
%{?systemd_requires}

%description
heir keeps a virtual IP address on a healthy Linux node. When the node that
holds the address fails, another one takes it over. It speaks VRRP versions 2
and 3, works next to keepalived, and can always tell why an address is where
it is.

%prep
%autosetup -a 1
mkdir -p .cargo
cat > .cargo/config.toml <<EOF
[source.crates-io]
replace-with = "vendored-sources"
[source.vendored-sources]
directory = "vendor"
EOF

%build
cargo build --release --locked --offline

%install
install -D -m 755 target/release/heir %{buildroot}%{_bindir}/heir
install -D -m 600 heir.example.toml %{buildroot}%{_sysconfdir}/heir/heir.toml
sed 's|/usr/local/bin|%{_bindir}|' heir.service > heir.packaged.service
install -D -m 644 heir.packaged.service %{buildroot}%{_unitdir}/heir.service

%check
cargo test --locked --offline

%post
%systemd_post heir.service

%preun
%systemd_preun heir.service

# No restart on upgrade: that would move the addresses at a moment nobody chose.
%postun
%systemd_postun heir.service

%files
%license LICENSE
%doc README.md heir.example.toml
%{_bindir}/heir
%{_unitdir}/heir.service
%dir %attr(700,root,root) %{_sysconfdir}/heir
%config(noreplace) %attr(600,root,root) %{_sysconfdir}/heir/heir.toml

%changelog
* Tue Dec 29 2026 partilian <339555751+partilian@users.noreply.github.com> - 0.3.1-1
- Bring clients back to the right node after two nodes were master at once

* Tue Dec 29 2026 partilian <339555751+partilian@users.noreply.github.com> - 0.3.0-1
- IPv6 addresses, over VRRP version 3

* Tue Dec 29 2026 partilian <339555751+partilian@users.noreply.github.com> - 0.2.3-1
- No more stalls of the main loop when addresses are announced
- A slow disk no longer delays advertisements and reloads

* Mon Dec 28 2026 partilian <339555751+partilian@users.noreply.github.com> - 0.2.2-1
- Ignore advertisements that have none of our addresses
- A signal no longer fails a running HTTP check

* Mon Dec 28 2026 partilian <339555751+partilian@users.noreply.github.com> - 0.2.1-1
- Take the address without a delay of 5 seconds after the interface came back

* Mon Dec 28 2026 partilian <339555751+partilian@users.noreply.github.com> - 0.2.0-1
- First package
