#!/bin/sh
# Prepare a privileged container (cgroup v2) to run a container runtime inside it: move every
# process into a child cgroup so that the controllers can be delegated to nested containers.
# Run once, right after the container has started.
set -e
cg=/sys/fs/cgroup
[ -f $cg/cgroup.controllers ] || exit 0
mkdir -p $cg/init
echo $$ > $cg/init/cgroup.procs
for p in $(cat $cg/cgroup.procs); do echo "$p" > $cg/init/cgroup.procs 2>/dev/null || true; done
echo "+$(sed 's/ / +/g' $cg/cgroup.controllers)" > $cg/cgroup.subtree_control
