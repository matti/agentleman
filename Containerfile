FROM registry.fedoraproject.org/fedora:45
RUN dnf install -y rust cargo && dnf clean all
WORKDIR /src
