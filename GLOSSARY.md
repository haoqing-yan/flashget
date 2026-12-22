# Glossary

The domain language of FlashGet. Terms here are implementation-free: they
describe the problem, not the code. Architecture reviews use these names for
seams and modules.

## Task

A unit of download work a user creates and controls. A Task has one status,
one destination, and one progress. HTTP and BitTorrent are two ways a Task is
fulfilled, but from the user's view they are the same thing: a download to
pause, resume, and remove.

## TaskStatus

The state of a Task as the user sees it: queued, checking, downloading, paused,
completed, or failed. A status is active while the Task still needs work, and
terminal once no further work is expected.

## TaskLifecycle

The seam through which every Task is created, listed, paused, resumed, removed,
and has its progress reported. Protocol differences do not cross this seam.

## TaskStore

The collection of all live Tasks and their protocol-specific slots. It owns
task identity and concurrency state.

## BtSession

The single BitTorrent network session shared by all BT Tasks. It owns peer
discovery, persistence, and the upload quota.

## Shutdown

The user's instruction to turn off the machine once all Tasks reach a terminal
successful state. It is a request that can be cancelled by any new Task
activity.

## AppError

A failure with a category and an optional preserved cause. Internal layers
speak in AppError so a bad URL, a disk fault, and a stalled torrent are
distinguishable. At the command seam it flattens to a readable string for the
front end while the structured form is recorded in the log.

## ErrorKind

The category of an AppError: input, not-found, config, io, network, torrent,
shutdown, or other. It is the dimension logs group on when diagnosing a run.

## Log seam

The single process-wide subscriber that writes diagnostics to a bounded file
under the config directory. A GUI build has no console, so this file is the
only durable record of what the application did.
