#!/bin/sh
#SBATCH --nodes=1
#SBATCH --ntasks=1
#SBATCH --time=00:03:00
set -eu
awk 'END {print NR}' "$1/data.txt" > "$2/count.txt"
