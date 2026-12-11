pub mod block_based;
pub mod context;
pub mod entity;
pub mod error;
pub mod manager;
pub mod model;
pub mod runner;
pub mod selector;
pub mod structure;
pub mod world;

pub use block_based::BlockBasedTest;
pub use context::{
    GameTestContext, GameTestFunction, GameTestSequence, get_test_function, register_test_function,
};
pub use entity::GameTestEntity;
pub use error::{GameTestError, GameTestResult};
pub use manager::{
    GameTestBatchReport, GameTestManager, GameTestOutcome, GameTestOutcomeStatus, GameTestReporter,
    GameTestRetryOptions, GameTestRunner, RecordingGameTestReporter, VERIFY_TEST_BATCH_SIZE,
};
pub use model::{GameTestDefinition, GameTestRotation, TestType};
pub use runner::{GameTestSession, GameTestState, TestRunner};
pub use selector::resource_selector_matches;
pub use structure::{
    GameTestPosition, GameTestStructureBlock, GameTestStructureEntity, GameTestStructureTemplate,
    TestBlockMode, TestStructureInstance, clear_placed_test, clear_structure_area,
    encase_structure, place_existing_structure, place_structure, place_structure_block_entity,
    place_structure_with_controller_rotation,
    place_structure_with_controller_rotation_and_entities, remove_barriers,
};
pub use world::{GameTestWorld, SimulatedPlayer};
