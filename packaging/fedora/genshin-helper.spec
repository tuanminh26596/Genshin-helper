# This package repacks prebuilt release binaries, so %build is empty and there
# is no debuginfo/debugsource to generate. Without this, rpmbuild fails on
# Fedora 45 with "Empty %files file .../debugsourcefiles.list".
%global debug_package %{nil}
%global _enable_debug_packages 0

Name:           genshin-helper
Version:        %{pkg_version}
Release:        1%{?dist}
Summary:        Genshin Impact map sync and navigation overlay
License:        %{pkg_license}
BuildArch:      x86_64
Source0:        genshin-helper-payload.tar.gz

%description
Genshin Helper provides map synchronization, navigation overlays, and a
browser bridge for Genshin Impact.

%prep
%setup -q -c -T

%build
:

%install
mkdir -p %{buildroot}
tar -xzf %{SOURCE0} -C %{buildroot}

%files
%{_bindir}/GenshinHelper
%{_bindir}/GenshinHelperHost
%{_datadir}/applications/genshin-helper.desktop
%{_datadir}/icons/hicolor/256x256/apps/genshin-helper.png
%license %{_datadir}/licenses/genshin-helper/LICENSE
%license %{_datadir}/licenses/genshin-helper/THIRD_PARTY_NOTICES.md
%license %{_datadir}/licenses/genshin-helper/THIRD_PARTY_LICENSES.md
%license %{_datadir}/licenses/genshin-helper/licenses/
%dir /usr/lib/mozilla/native-messaging-hosts
%dir /usr/lib64/mozilla/native-messaging-hosts
%dir /etc/opt/chrome/native-messaging-hosts
%dir /etc/chromium/native-messaging-hosts
%config(noreplace) /usr/lib/mozilla/native-messaging-hosts/com.genshinhelper.host.json
%config(noreplace) /usr/lib64/mozilla/native-messaging-hosts/com.genshinhelper.host.json
%config(noreplace) /etc/opt/chrome/native-messaging-hosts/com.genshinhelper.host.json
%config(noreplace) /etc/chromium/native-messaging-hosts/com.genshinhelper.host.json
