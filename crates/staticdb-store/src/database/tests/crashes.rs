//! Crashes and broken disks at every single step of a few commits, with the whole database.

use super::random::{GROUPS, World, address_in, partition_key, pull_the_plug};
use super::*;
use staticdb_types::testing::Random;

pub(super) fn block_on<T>(future: impl Future<Output = T>) -> T {
    let mut builder = tokio::runtime::Builder::new_current_thread();
    let runtime = builder.enable_time().build().unwrap();
    runtime.block_on(future)
}

/// Three disks that have some data already. If the seed is odd, they are nearly full, and some commits
/// are refused. The hash decides which disk has which keys, and not every collection can have all of them,
/// so it tries more seeds until each disk has enough.
async fn start(mut seed: u64) -> World {
    let (mut world, database) = loop {
        let mut world = World::new(seed, 3);
        let database = world.open().await;
        for _ in 0..8 {
            world.create(&database).await;
        }
        let mut groups = [0; 3];
        for key in (0..GROUPS).map(partition_key) {
            let all = database.collections();
            let can_have = |one: &Collection| address_in(one, &key, 0).is_some();
            let store_no = store_of(&database, &key).unwrap() as usize;
            groups[store_no - 1] += usize::from(all.iter().any(can_have));
        }
        if groups.iter().all(|&count| count >= GROUPS / 4) {
            break (world, database);
        }
        database.close().await;
        seed += 2;
    };
    for _ in 0..40 {
        world.commit(&database).await;
    }
    database.close().await;
    world.inspect();
    world
}

/// One commit for each partition key, with small and large values of all kinds. Each is there completely
/// or not at all, whichever disk has failed and how. Gives whether the fault has hit something.
async fn fail_once(world: &mut World, bad: usize, fault: Fault, step: u64) -> bool {
    FakeDisk::share_power(&world.disks);
    let database = world.open().await;
    world.disks[bad].plan(fault);
    for number in 0..GROUPS {
        // The disks take turns.
        world.commit_to(&database, number * 7 % GROUPS).await;
        world.read(&database, false).await;
    }
    let was_hit = world.disks[bad].steps() >= step;
    world.disks = pull_the_plug(&world.disks, &mut Random(step));
    drop(database);
    world.inspect();
    was_hit
}

#[test]
fn commits_are_all_or_nothing_at_every_step() {
    let faults = [Fault::PowerCut, Fault::Fail, Fault::Forget, Fault::Broken];
    // The disks of the second one are nearly full.
    let worlds = &[2, 13].map(|seed| block_on(start(seed)));
    let run = |full: usize, bad: usize, fault: fn(u64) -> Fault| {
        let mut seen = [0; 4];
        for step in 1.. {
            let mut world = worlds[full].copy();
            let was_hit = block_on(fail_once(&mut world, bad, fault(step), step));
            let refused = world.seen.refused;
            seen[full] += refused;
            // After that, all of it works again.
            let database = block_on(world.open());
            for _ in 0..3 {
                block_on(world.commit(&database));
            }
            block_on(database.close());
            world.inspect();
            assert_eq!(world.seen.refused, refused);
            seen[2] += world.seen.saved;
            seen[3] += world.seen.large;
            if !was_hit {
                assert!(step > 15, "it has more steps than that");
                break;
            }
        }
        seen
    };
    let seen = thread::scope(|scope| {
        let disks = [0, 1]
            .into_iter()
            .flat_map(|full| (0..3).map(move |bad| (full, bad)));
        let cases = disks.flat_map(|(full, bad)| faults.map(|fault| (full, bad, fault)));
        let threads: Vec<_> = cases
            .map(|(full, bad, fault)| scope.spawn(move || run(full, bad, fault)))
            .collect();
        let seen = threads.into_iter().map(|thread| thread.join().unwrap());
        seen.fold([0; 4], |a, b| std::array::from_fn(|at| a[at] + b[at]))
    });
    println!("refused, in full disks, saved, large: {seen:?}");
    assert!(seen.iter().all(|&count| count > 200), "{seen:?}");
}
