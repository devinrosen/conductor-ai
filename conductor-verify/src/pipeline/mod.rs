//! The modules have the paths they have in `conductor_core::pipeline`, which re-exports them. Only
//! modules are here: core's `env_value` is both a module and a function of it.

#[cfg(test)]
mod ci_steps;
pub mod command_order;
pub mod env_value;
pub mod setting_names;
pub mod test_names;
pub mod verify_config;
pub mod verify_plan;
pub mod verify_run;
