#!/bin/zsh
# Launcher: ./buckshot.sh | ./buckshot.sh stop | ./buckshot.sh supervise   (run folder: ./run)
D=${0:A:h}; B=$D/target/release/buckshot; R=$D/run
mkdir -p $R
case "${1:-}" in
  stop) $B stop --dir $R; pkill -f "$B supervise"; echo "buckshot stopped" ;;
  supervise) nohup $B supervise --dir $R >> $R/supervise.out 2>&1 & echo "supervisor started" ;;
  *) if pgrep -f "$B --dir" >/dev/null; then echo "already running"; exit 0; fi
     cd $D && nohup $B --dir $R --table $D/tables/$(ls $D/tables | head -1) >> $R/buckshot.log 2>&1 & echo "buckshot started" ;;
esac
